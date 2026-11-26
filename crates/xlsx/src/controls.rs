//! Reading worksheet Form Controls (`ctrlProp` / VML `<x:ClientData>`) and ActiveX TextBox
//! controls (`xl/activeX/activeX*.xml` + `<controls>`), populating [`Sheet::controls`] while
//! keeping passthrough XML/VML intact for round-trip saving.

use gridcraft_core::{CellRef, MAX_COLS, MAX_ROWS, Value};
use gridcraft_model::{Anchor, AnchorMode, Sheet, SheetControl, SheetControlKind, Workbook};

use crate::package::Rel;
use crate::read::Ctx;
use crate::tables::EMU_PER_PX;
use crate::xml::El;

/// Microsoft Forms 2.0 TextBox CLSID (`{8BD21D10-EC42-11CE-9E0D-00AA006002F3}`).
const ACTIVEX_TEXTBOX_CLSID: &str = "8BD21D10-EC42-11CE-9E0D-00AA006002F3";

#[derive(Clone, Debug, Default)]
struct VmlControlShape {
    spid: Option<u32>,
    vml_id: String,
    object_type: String,
    anchor: Option<Anchor>,
    linked_cell: Option<String>,
    text: String,
    used: bool,
}

fn emu_px(v: Option<i64>) -> f32 {
    v.map(|e| (e as f64 / EMU_PER_PX).clamp(-1e7, 1e7) as f32).unwrap_or(0.0)
}

fn marker(e: &El) -> (CellRef, f32, f32) {
    let num = |n: &str| e.child(n).and_then(|c| c.text.trim().parse::<i64>().ok());
    let col = num("col").unwrap_or(0).clamp(0, MAX_COLS as i64 - 1) as u32;
    let row = num("row").unwrap_or(0).clamp(0, MAX_ROWS as i64 - 1) as u32;
    (CellRef::new(row, col), emu_px(num("colOff")).max(0.0), emu_px(num("rowOff")).max(0.0))
}

fn read_control_pr_anchor(anchor_el: &El, sheet: &Sheet) -> Option<Anchor> {
    let (cell, dx, dy) = marker(anchor_el.child("from")?);
    let (to, tdx, tdy) = anchor_el.child("to").map(marker).unwrap_or((cell, dx, dy));
    let x1 = sheet.col_left(cell.col) + f64::from(dx);
    let y1 = sheet.row_top(cell.row) + f64::from(dy);
    let x2 = sheet.col_left(to.col) + f64::from(tdx);
    let y2 = sheet.row_top(to.row) + f64::from(tdy);
    let move_with = anchor_el.flag("moveWithCells", false);
    let size_with = anchor_el.flag("sizeWithCells", false);
    let mode = match (move_with, size_with) {
        (true, true) => AnchorMode::MoveAndSize,
        (true, false) => AnchorMode::MoveOnly,
        (false, _) => AnchorMode::Absolute,
    };
    Some(Anchor {
        cell,
        dx,
        dy,
        width: (x2 - x1).max(0.0) as f32,
        height: (y2 - y1).max(0.0) as f32,
        mode,
    })
}

fn parse_spid(s: &str) -> Option<u32> {
    if let Ok(n) = s.trim().parse::<u32>() {
        return Some(n);
    }
    let tail = s.rsplit("_s").next()?;
    let digits: String = tail.chars().take_while(char::is_ascii_digit).collect();
    (!digits.is_empty()).then(|| digits.parse::<u32>().ok()).flatten()
}

fn vml_bool_child(cd: &El, name: &str, default_when_absent: bool) -> bool {
    let Some(c) = cd.child(name) else {
        return default_when_absent;
    };
    let t = c.text.trim();
    if t.is_empty() {
        true
    } else {
        !matches!(t.to_ascii_lowercase().as_str(), "false" | "0" | "f" | "no")
    }
}

fn parse_vml_anchor(text: &str, cd: &El, sheet: &Sheet) -> Option<Anchor> {
    let nums: Vec<f64> = text.split(',').filter_map(|p| p.trim().parse::<f64>().ok()).collect();
    if nums.len() < 8 {
        return None;
    }
    let c0 = nums.first().copied()?.clamp(0.0, (MAX_COLS - 1) as f64) as u32;
    let dx0 = nums.get(1).copied()?.max(0.0);
    let r0 = nums.get(2).copied()?.clamp(0.0, (MAX_ROWS - 1) as f64) as u32;
    let dy0 = nums.get(3).copied()?.max(0.0);
    let c1 = nums.get(4).copied()?.clamp(0.0, (MAX_COLS - 1) as f64) as u32;
    let dx1 = nums.get(5).copied()?.max(0.0);
    let r1 = nums.get(6).copied()?.clamp(0.0, (MAX_ROWS - 1) as f64) as u32;
    let dy1 = nums.get(7).copied()?.max(0.0);
    let x1 = sheet.col_left(c0) + dx0;
    let y1 = sheet.row_top(r0) + dy0;
    let x2 = sheet.col_left(c1) + dx1;
    let y2 = sheet.row_top(r1) + dy1;
    let move_with = vml_bool_child(cd, "MoveWithCells", true);
    let size_with = vml_bool_child(cd, "SizeWithCells", false);
    let mode = match (move_with, size_with) {
        (true, true) => AnchorMode::MoveAndSize,
        (true, false) => AnchorMode::MoveOnly,
        (false, _) => AnchorMode::Absolute,
    };
    Some(Anchor {
        cell: CellRef::new(r0, c0),
        dx: dx0 as f32,
        dy: dy0 as f32,
        width: (x2 - x1).max(0.0) as f32,
        height: (y2 - y1).max(0.0) as f32,
        mode,
    })
}

fn collect_el_text(el: &El, out: &mut String, depth: usize) {
    if depth > 32 {
        return;
    }
    if !el.text.is_empty() {
        out.push_str(&el.text);
    }
    for ch in &el.children {
        collect_el_text(ch, out, depth + 1);
    }
}

fn normalize_linked_cell(raw: &str) -> Option<String> {
    let t = raw.trim().trim_start_matches('=').trim();
    if t.is_empty() {
        return None;
    }
    match t.rsplit_once('!') {
        Some((sh, cell_part)) => {
            let cell = CellRef::parse(&cell_part.trim().replace('$', ""))?;
            Some(format!("{}!{}", sh.trim(), cell.a1()))
        }
        None => {
            let cell = CellRef::parse(&t.replace('$', ""))?;
            Some(cell.a1())
        }
    }
}

fn read_vml_shapes(cx: &mut Ctx<'_>, rels: &[Rel], sheet: &Sheet) -> Vec<VmlControlShape> {
    let mut out = Vec::new();
    for rel in rels.iter().filter(|r| r.kind == "vmlDrawing") {
        let Ok(Some(root)) = cx.pkg.read_xml(&rel.target) else { continue };
        collect_vml_shapes_rec(&root, sheet, &mut out, 0);
    }
    out
}

fn collect_vml_shapes_rec(el: &El, sheet: &Sheet, out: &mut Vec<VmlControlShape>, depth: usize) {
    if depth > 16 {
        return;
    }
    if el.name == "shape" {
        if let Some(cd) = el.child("ClientData") {
            let object_type = cd.attr("ObjectType").unwrap_or("").trim().to_string();
            if !object_type.eq_ignore_ascii_case("Note") {
                let spid = el.attr("spid").and_then(parse_spid).or_else(|| el.attr("id").and_then(parse_spid));
                let vml_id = el.attr("id").unwrap_or("").trim().to_string();
                let anchor = cd.child("Anchor").and_then(|a| parse_vml_anchor(&a.text, cd, sheet));
                let linked_cell = cd.child("FmlaLink").and_then(|f| normalize_linked_cell(&f.text));
                let mut text = String::new();
                if let Some(tb) = el.child("textbox") {
                    collect_el_text(tb, &mut text, 0);
                }
                out.push(VmlControlShape {
                    spid,
                    vml_id,
                    object_type,
                    anchor,
                    linked_cell,
                    text: text.trim().to_string(),
                    used: false,
                });
            }
        }
        return;
    }
    for c in &el.children {
        collect_vml_shapes_rec(c, sheet, out, depth + 1);
    }
}

fn is_activex_textbox(el: &El) -> bool {
    if el.name != "ocx" {
        return false;
    }
    if let Some(clsid) = el.attr("classid") {
        let clean = clsid.trim().trim_start_matches('{').trim_end_matches('}');
        if clean.eq_ignore_ascii_case(ACTIVEX_TEXTBOX_CLSID) {
            return true;
        }
    }
    for key in ["progId", "progid"] {
        if let Some(prog) = el.attr(key)
            && prog.trim().get(..13).is_some_and(|p| p.eq_ignore_ascii_case("Forms.TextBox"))
        {
            return true;
        }
    }
    false
}

fn value_as_control_text(v: &Value) -> String {
    match v {
        Value::Empty => String::new(),
        Value::Text(s) => s.to_string(),
        other => other.display(),
    }
}

fn initial_text_on_sheet(sheet: &Sheet, linked_cell: Option<&str>, fallback: &str) -> String {
    let Some(lc) = linked_cell else {
        return fallback.to_string();
    };
    let cell_str = match lc.rsplit_once('!') {
        Some((sh_part, body)) => {
            let unquoted = sh_part.trim_matches('\'').replace("''", "'");
            if !unquoted.eq_ignore_ascii_case(&sheet.name) {
                return fallback.to_string();
            }
            body
        }
        None => lc,
    };
    let Some(c) = CellRef::parse(&cell_str.replace('$', "")) else {
        return fallback.to_string();
    };
    value_as_control_text(&sheet.value(c))
}

fn find_controls_elements(root: &El) -> Vec<(&El, Option<&El>)> {
    let mut out = Vec::new();
    for child in &root.children {
        let controls_container = if child.name == "controls" {
            Some(child)
        } else if child.name == "AlternateContent" {
            child.child("Choice").and_then(|c| c.child("controls"))
        } else {
            None
        };
        let Some(controls) = controls_container else { continue };
        for entry in &controls.children {
            if entry.name == "control" {
                out.push((entry, None));
            } else if entry.name == "AlternateContent" {
                let choice_ctrl = entry.child("Choice").and_then(|c| c.child("control"));
                let fallback_ctrl = entry.child("Fallback").and_then(|c| c.child("control"));
                if let Some(primary) = choice_ctrl.or(fallback_ctrl) {
                    let secondary = if choice_ctrl.is_some() { fallback_ctrl } else { None };
                    out.push((primary, secondary));
                }
            }
        }
    }
    out
}

/// Reads worksheet controls into `sheet.controls` and returns `true` iff the sheet has at least
/// one control AND every control on the sheet is a supported `TextBox`.
pub(crate) fn read_sheet_controls(cx: &mut Ctx<'_>, root: &El, rels: &[Rel], sheet: &mut Sheet) -> bool {
    let mut vml_shapes = read_vml_shapes(cx, rels, sheet);
    let control_entries = find_controls_elements(root);
    let mut all_supported = true;
    let mut saw_any = false;

    for (ctrl_el, fallback_el) in control_entries {
        saw_any = true;
        let rid = ctrl_el.attr("id").or_else(|| fallback_el.and_then(|f| f.attr("id")));
        let Some(rel) = rid.and_then(|id| rels.iter().find(|r| r.id == id)) else {
            all_supported = false;
            continue;
        };

        let mut prop_linked_cell: Option<String> = None;
        let supported = match rel.kind.as_str() {
            "control" => match cx.pkg.read_xml(&rel.target) {
                Ok(Some(ocx)) => is_activex_textbox(&ocx),
                _ => false,
            },
            "ctrlProp" => match cx.pkg.read_xml(&rel.target) {
                Ok(Some(fp)) => {
                    prop_linked_cell = fp.attr("fmlaLink").and_then(normalize_linked_cell);
                    fp.attr("objectType").is_some_and(|t| t.trim().eq_ignore_ascii_case("Edit"))
                }
                _ => false,
            },
            _ => false,
        };

        let shape_id = ctrl_el.attr_u32("shapeId");
        let fallback_shape_id = fallback_el.and_then(|f| f.attr_u32("shapeId"));
        let raw_name = ctrl_el.attr("name").or_else(|| fallback_el.and_then(|f| f.attr("name"))).unwrap_or("").trim();

        // Match corresponding VML shape if present so we don't process it twice and can fall back to its anchor/link.
        let vml_idx = vml_shapes.iter().position(|v| {
            !v.used
                && ((shape_id.is_some() && v.spid == shape_id)
                    || (fallback_shape_id.is_some() && v.spid == fallback_shape_id)
                    || (!raw_name.is_empty() && v.vml_id.eq_ignore_ascii_case(raw_name)))
        });
        if let Some(vi) = vml_idx
            && let Some(v) = vml_shapes.get_mut(vi)
        {
            v.used = true;
        }
        let vml_ref = vml_idx.and_then(|vi| vml_shapes.get(vi));

        if !supported {
            all_supported = false;
            continue;
        }

        let ctrl_pr = ctrl_el.child("controlPr");
        let anchor = ctrl_pr
            .and_then(|cp| cp.child("anchor"))
            .and_then(|a| read_control_pr_anchor(a, sheet))
            .or_else(|| vml_ref.and_then(|v| v.anchor));
        let Some(anchor) = anchor else {
            all_supported = false;
            continue;
        };

        let linked_cell = ctrl_pr
            .and_then(|cp| cp.attr("linkedCell"))
            .and_then(normalize_linked_cell)
            .or(prop_linked_cell)
            .or_else(|| vml_ref.and_then(|v| v.linked_cell.clone()));

        let id = cx.next_object_id();
        let name = if !raw_name.is_empty() {
            raw_name.to_string()
        } else if let Some(v) = vml_ref.filter(|v| !v.vml_id.is_empty() && !v.vml_id.starts_with("_x0000_s")) {
            v.vml_id.clone()
        } else {
            format!("TextBox{}", sheet.controls.len() + 1)
        };
        let fallback_text = vml_ref.map_or("", |v| v.text.as_str());
        let text = initial_text_on_sheet(sheet, linked_cell.as_deref(), fallback_text);

        sheet.controls.push(SheetControl { id, name, kind: SheetControlKind::TextBox, anchor, linked_cell, text });
    }

    // Legacy VML-only form controls (when `<controls>` didn't list them).
    for v in &vml_shapes {
        if v.used {
            continue;
        }
        if v.object_type.eq_ignore_ascii_case("Edit") {
            saw_any = true;
            if let Some(anchor) = v.anchor {
                let id = cx.next_object_id();
                let name = if !v.vml_id.is_empty() && !v.vml_id.starts_with("_x0000_s") {
                    v.vml_id.clone()
                } else {
                    format!("TextBox{}", sheet.controls.len() + 1)
                };
                let text = initial_text_on_sheet(sheet, v.linked_cell.as_deref(), &v.text);
                sheet.controls.push(SheetControl {
                    id,
                    name,
                    kind: SheetControlKind::TextBox,
                    anchor,
                    linked_cell: v.linked_cell.clone(),
                    text,
                });
            } else {
                all_supported = false;
            }
        } else if !v.object_type.eq_ignore_ascii_case("Pict") {
            // Unmatched non-Edit VML form control (Button, CheckBox, Drop, etc.).
            saw_any = true;
            all_supported = false;
        }
    }

    saw_any && all_supported && !sheet.controls.is_empty()
}

/// Populates initial `SheetControl.text` for controls whose `linked_cell` targets another sheet.
pub(crate) fn sync_cross_sheet_control_texts(wb: &mut Workbook) {
    let mut updates: Vec<(usize, usize, String)> = Vec::new();
    for (si, sh) in wb.sheets.iter().enumerate() {
        for (ci, ctrl) in sh.controls.iter().enumerate() {
            let Some(lc) = ctrl.linked_cell.as_deref() else { continue };
            let Some((sh_part, body)) = lc.rsplit_once('!') else { continue };
            let target_name = sh_part.trim_matches('\'').replace("''", "'");
            let Some(tsi) = wb.sheet_index(&target_name) else { continue };
            if tsi == si {
                continue;
            }
            let Some(cell) = CellRef::parse(&body.replace('$', "")) else { continue };
            let Some(target_sh) = wb.sheet(tsi) else { continue };
            updates.push((si, ci, value_as_control_text(&target_sh.value(cell))));
        }
    }
    for (si, ci, text) in updates {
        if let Some(ctrl) = wb.sheet_mut(si).and_then(|s| s.controls.get_mut(ci)) {
            ctrl.text = text;
        }
    }
}
