//! Interactive worksheet controls (`SheetControl::TextBox`): freeze-pane-clipped painting,
//! hit-testing, and live-synced `TextEdit` execution via `control.setText`.

use egui::{Align2, Color32, EventFilter, FontFamily, FontId, Key, Modifiers, Painter, Pos2, Rect, Stroke, StrokeKind, TextEdit, pos2, vec2};
use gridcraft_engine::model::{Sheet, SheetControl, SheetControlKind};
use serde_json::json;

use crate::{
    SheetApp,
    grid::Geo,
    theme::{self, Tokens},
};

#[derive(Clone, Debug)]
pub struct EditState {
    pub id: u32,
    pub text: String,
    uid: u64,
    sheet: usize,
    coalesced: bool,
    request_focus: bool,
    rect: Option<Rect>,
}

pub(crate) fn editor_id() -> egui::Id {
    egui::Id::new("gridcraft.control_box_editor")
}

/// Computes `(screen_rect, clipped_visible_rect)` for a non-degenerate `TextBox` control,
/// clipping strictly to the freeze-pane quadrant of `ctrl.anchor.cell` so scrolled controls
/// never bleed over frozen rows/columns or row/column headers.
pub(crate) fn visible_rect(geo: &Geo, sh: &Sheet, ctrl: &SheetControl) -> Option<(Rect, Rect)> {
    if ctrl.is_degenerate() || ctrl.kind != SheetControlKind::TextBox {
        return None;
    }
    let logical_rect = crate::chartview::anchor_rect(geo, sh, &ctrl.anchor);
    let split = pos2(geo.cells.left() + geo.frozen_w, geo.cells.top() + geo.frozen_h);
    let (x0, x1) = if ctrl.anchor.cell.col < geo.fc {
        (geo.cells.left(), split.x)
    } else {
        (split.x, geo.cells.right())
    };
    let (y0, y1) = if ctrl.anchor.cell.row < geo.fr {
        (geo.cells.top(), split.y)
    } else {
        (split.y, geo.cells.bottom())
    };
    let logical_pane = Rect::from_min_max(pos2(x0, y0), pos2(x1, y1)).intersect(geo.cells);
    if !logical_pane.is_positive() {
        return None;
    }
    let screen_rect = geo.mirror_rect(logical_rect);
    let screen_pane = geo.mirror_rect(logical_pane);
    let vis_rect = screen_rect.intersect(screen_pane);
    if !vis_rect.is_positive() {
        return None;
    }
    Some((screen_rect, vis_rect))
}

/// Hit-tests non-degenerate `TextBox` controls in reverse z-order against `logical_pos`
/// (the mirrored sheet-space position used in `grid::interact`).
pub(crate) fn hit(geo: &Geo, sh: &Sheet, logical_pos: Pos2) -> Option<u32> {
    let screen_pos = geo.mirror_pos(logical_pos);
    for ctrl in sh.controls.iter().rev() {
        if let Some((_, vis_rect)) = visible_rect(geo, sh, ctrl)
            && vis_rect.contains(screen_pos)
        {
            return Some(ctrl.id);
        }
    }
    None
}

/// Paints all visible non-degenerate `TextBox` controls in screen coordinates, clipped to their
/// respective freeze-pane quadrants.
pub(crate) fn paint_controls(app: &SheetApp, painter: &Painter, geo: &Geo, sh: &Sheet, tk: &Tokens) {
    let radius = (3.0 * geo.z).clamp(1.5, 5.0);
    let font_px = (13.5 * geo.z).clamp(9.0, 28.0);
    let font = FontId::new(font_px, FontFamily::Name(theme::CELL.into()));
    let text_color = Color32::from_rgb(0x1F, 0x23, 0x28);
    let border_idle = Color32::from_rgb(0xB4, 0xB8, 0xBE);

    for ctrl in &sh.controls {
        let Some((screen_rect, vis_rect)) = visible_rect(geo, sh, ctrl) else {
            continue;
        };
        let editing = app.editing_control(ctrl.id);
        let p = painter.with_clip_rect(vis_rect);
        p.rect_filled(screen_rect.translate(vec2(0.0, 1.0)), radius, Color32::from_black_alpha(16));
        p.rect_filled(screen_rect, radius, Color32::WHITE);
        let stroke = if editing {
            Stroke::new(2.0, tk.accent)
        } else {
            Stroke::new(1.0, border_idle)
        };
        p.rect_stroke(screen_rect, radius, stroke, StrokeKind::Inside);

        if !editing && !ctrl.text.is_empty() {
            let pad_x = (8.0 * geo.z).min((screen_rect.width() * 0.25).max(2.0));
            let text_clip = vis_rect.intersect(screen_rect.shrink2(vec2(pad_x.min(screen_rect.width() * 0.45), 1.0)));
            if text_clip.is_positive() {
                let tp = painter.with_clip_rect(text_clip);
                tp.text(
                    pos2(screen_rect.left() + pad_x, screen_rect.center().y),
                    Align2::LEFT_CENTER,
                    &ctrl.text,
                    font.clone(),
                    text_color,
                );
            }
        }
    }
}

impl SheetApp {
    pub fn begin_control_edit(&mut self, id: u32) -> bool {
        if !self.commit_edit(0, 0, false, false) {
            return false;
        }
        if let Err(e) = self.commit_text_box_edit() {
            self.message = Some(("Text Box".into(), crate::clean_error(&e)));
            return false;
        }
        let Some(d) = self.session.active() else {
            return false;
        };
        let Some(sh) = d.wb.active() else {
            return false;
        };
        let Some(ctrl) = sh.controls.iter().find(|c| c.id == id && !c.is_degenerate() && c.kind == SheetControlKind::TextBox) else {
            return false;
        };
        let (uid, sheet, cur_text) = (d.uid, d.wb.active_sheet, ctrl.text.clone());
        if let Some(ed) = self.control_editor.as_mut()
            && ed.id == id
            && ed.uid == uid
            && ed.sheet == sheet
        {
            ed.request_focus = true;
            return true;
        }
        self.control_editor = Some(EditState {
            id,
            text: cur_text,
            uid,
            sheet,
            coalesced: false,
            request_focus: true,
            rect: None,
        });
        self.selected_chart = None;
        self.grid.drag = crate::grid::Drag::None;
        self.grid.drag_select = false;
        true
    }

    pub fn close_control_edit(&mut self) {
        self.control_editor = None;
    }

    pub(crate) fn editing_control(&self, id: u32) -> bool {
        self.control_editor.as_ref().is_some_and(|ed| ed.id == id && self.view_key() == Some((ed.uid, ed.sheet)))
    }
}

/// Closes an active control editor on `Escape`, `Enter`, outside pointer press, or sheet/document switch
/// before ribbon/tabs/grid interactions run.
pub(crate) fn before_ui(app: &mut SheetApp, ctx: &egui::Context) {
    let Some(ed) = app.control_editor.as_ref() else {
        return;
    };
    if app.view_key() != Some((ed.uid, ed.sheet)) {
        app.close_control_edit();
        ctx.memory_mut(|m| m.surrender_focus(editor_id()));
        return;
    }
    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape) || i.consume_key(Modifiers::NONE, Key::Enter)) {
        app.close_control_edit();
        ctx.memory_mut(|m| m.surrender_focus(editor_id()));
        return;
    }
    let outside = ctx.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| ed.rect.is_none_or(|r| !r.contains(p))));
    if outside {
        app.close_control_edit();
        ctx.memory_mut(|m| m.surrender_focus(editor_id()));
    }
}

pub(crate) fn show(app: &mut SheetApp, ui: &mut egui::Ui, geo: &Geo, sh: &Sheet) {
    let Some(mut ed) = app.control_editor.take() else {
        return;
    };
    let id = editor_id();
    if app.view_key() != Some((ed.uid, ed.sheet)) {
        ui.ctx().memory_mut(|m| m.surrender_focus(id));
        return;
    }
    let Some(ctrl) = sh.controls.iter().find(|c| c.id == ed.id && !c.is_degenerate() && c.kind == SheetControlKind::TextBox) else {
        ui.ctx().memory_mut(|m| m.surrender_focus(id));
        return;
    };
    let Some((screen_rect, vis_rect)) = visible_rect(geo, sh, ctrl) else {
        // Control scrolled completely out of view (e.g. under a frozen row): clean up focus immediately.
        ui.ctx().memory_mut(|m| m.surrender_focus(id));
        return;
    };
    let save = ui.input_mut(|i| {
        if i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::S) {
            Some("file.saveAs")
        } else if i.consume_key(Modifiers::COMMAND, Key::S) {
            Some("file.save")
        } else {
            None
        }
    });

    ed.text = ctrl.text.clone();
    let prev = ed.text.clone();
    ed.rect = Some(vis_rect);

    let pad_x = (8.0 * geo.z).min((screen_rect.width() * 0.25).max(2.0));
    let font_px = (13.5 * geo.z).clamp(9.0, 28.0);
    let inner = screen_rect.shrink2(vec2(pad_x.min(screen_rect.width() * 0.45), 2.0));
    let inner_vis = vis_rect.intersect(inner);
    if !inner_vis.is_positive() {
        ui.ctx().memory_mut(|m| m.surrender_focus(id));
        return;
    }

    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(id)
            .max_rect(inner)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    child.set_clip_rect(inner_vis);
    let mut output = TextEdit::singleline(&mut ed.text)
        .id(id)
        .font(FontId::new(font_px, FontFamily::Name(theme::CELL.into())))
        .text_color(Color32::from_rgb(0x1F, 0x23, 0x28))
        .frame(egui::Frame::NONE)
        .margin(egui::Margin::ZERO)
        .desired_width(inner.width())
        .char_limit(32_767)
        .vertical_align(egui::Align::Center)
        .min_size(inner.size())
        .lock_focus(true)
        .event_filter(EventFilter {
            tab: true,
            horizontal_arrows: true,
            vertical_arrows: true,
            escape: true,
        })
        .show(&mut child);

    if ed.request_focus {
        output.response.request_focus();
        ed.request_focus = false;
        let end = egui::text::CCursor::new(ed.text.chars().count());
        output.state.cursor.set_char_range(Some(egui::text::CCursorRange::one(end)));
        output.state.store(ui.ctx(), id);
    } else if !output.response.has_focus() && app.dialog.is_none() && app.message.is_none() {
        output.response.request_focus();
    }

    let changed = ed.text != prev;
    let coalesce = ed.coalesced;
    if changed {
        ed.coalesced = true;
    }
    app.control_editor = Some(ed);

    if changed {
        if let Err(e) = app.session.execute(
            "control.setText",
            json!({
                "id": ctrl.id,
                "text": app.control_editor.as_ref().map(|s| s.text.as_str()).unwrap_or(""),
                "coalesce": coalesce,
            }),
        ) {
            app.message = Some(("Control".into(), crate::clean_error(&e.to_string())));
        } else {
            app.after_engine();
        }
    }

    if let Some(command) = save {
        app.run_or_alert(command, json!({}));
    }
}
