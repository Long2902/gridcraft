//! Execution of recognized worksheet/control `.AutoFilter` VBA event bindings, two-way
//! synchronization between `SheetControl.text` and `linked_cell`, and the internal
//! `control.setText` command.

use gridcraft_calc::{Calc, Key};
use gridcraft_core::{CellRef, Value};
use gridcraft_model::{
    AutoFilter, Cell, FilterCriterion, VbaAutoFilterAction, VbaAutoFilterTarget, VbaEventTrigger, VbaFilterOp, VbaTextAtom, Workbook,
};
use serde_json::{Value as Json, json};

use crate::cmd::{CommandSpec, bad, cmd, edit, has_doc, split_sheet, str_param, target_sheet, u32_param};
use crate::selection::current_region;
use crate::{Result, Session};

/// Maximum recursion depth for cascading control/worksheet event handlers.
pub const MAX_VBA_DEPTH: usize = 4;

pub(crate) fn specs() -> Vec<CommandSpec> {
    vec![cmd!(
        "control.setText",
        "Edit Control",
        [],
        None,
        "{id?: u32, name?: \"TextBox2\", text: \"...\", sheet?, coalesce?: bool}",
        has_doc,
        control_set_text
    )]
}

/// Resolves a control's `linked_cell` (`"B3"` or `"Sheet2!B3"`) to `(sheet_index, CellRef)`.
pub(crate) fn resolve_linked_cell(wb: &Workbook, control_sheet: usize, linked: Option<&str>) -> Option<(usize, CellRef)> {
    let raw = linked?.trim().trim_start_matches('=').trim();
    if raw.is_empty() {
        return None;
    }
    let (sh_opt, body) = split_sheet(raw);
    let si = match sh_opt {
        Some(name) => wb.sheet_index(&name)?,
        None => control_sheet,
    };
    let cell = CellRef::parse(&body.trim().replace('$', ""))?;
    Some((si, cell))
}

pub(crate) fn cell_to_control_text(wb: &Workbook, sheet: usize, cell: CellRef) -> String {
    let Some(sh) = wb.sheet(sheet) else {
        return String::new();
    };
    match sh.value_ref(cell) {
        None | Some(Value::Empty) => String::new(),
        Some(Value::Text(t)) => {
            let fmt = wb.styles.get(sh.style_id(cell)).num_fmt.as_str();
            if fmt == "General" || fmt == "@" {
                t.to_string()
            } else {
                crate::display::cell_text(wb, sh, cell)
            }
        }
        Some(_) => crate::display::cell_text(wb, sh, cell),
    }
}

fn control_set_text(s: &mut Session, p: &Json) -> Result<Json> {
    let sheet = target_sheet(s, p)?;
    let want_id = u32_param(p, "id");
    let want_name = str_param(p, "name");
    if want_id.is_none() && want_name.is_none() {
        return Err(bad("control.setText", "missing `id` or `name`"));
    }
    let new_text = p
        .get("text")
        .or_else(|| p.get("value"))
        .map(crate::cmd::edit::json_to_input)
        .ok_or_else(|| bad("control.setText", "missing `text`"))?;

    let (ctrl_idx, ctrl_id, ctrl_name, linked_cell, noop) = {
        let d = s.doc()?;
        let sh = d.wb.sheet(sheet).ok_or(crate::EngineError::NoDocument)?;
        let idx = sh
            .controls
            .iter()
            .position(|c| match (want_id, want_name) {
                (Some(id), _) => c.id == id,
                (None, Some(n)) => c.name.eq_ignore_ascii_case(n),
                (None, None) => false,
            })
            .ok_or_else(|| bad("control.setText", "no such control on sheet"))?;
        let ctrl = sh.controls.get(idx).ok_or_else(|| bad("control.setText", "no such control on sheet"))?;
        let linked_matches = match resolve_linked_cell(&d.wb, sheet, ctrl.linked_cell.as_deref()) {
            Some((lsi, lcell)) => cell_to_control_text(&d.wb, lsi, lcell) == new_text,
            None => true,
        };
        (idx, ctrl.id, ctrl.name.clone(), ctrl.linked_cell.clone(), ctrl.text == new_text && linked_matches)
    };

    if noop {
        return Ok(json!({"id": ctrl_id, "name": ctrl_name, "text": new_text}));
    }

    edit(s, |cx| {
        if let Some(ctrl) = cx.sheet_mut(sheet)?.controls.get_mut(ctrl_idx) {
            ctrl.text = new_text.clone();
        }
        cx.vba_control_changes.push((sheet, ctrl_name.clone(), Some(ctrl_idx)));
        if let Some((lsi, lcell)) = resolve_linked_cell(&cx.wb, sheet, linked_cell.as_deref()) {
            let style = cx.wb.sheet(lsi).map(|sh| sh.style_id(lcell)).unwrap_or_default();
            let sh = cx.sheet_mut(lsi)?;
            if new_text.is_empty() {
                let empty_cell = Cell { value: Value::Empty, formula: None, style };
                if empty_cell.is_blank() {
                    sh.remove_cell(lcell);
                } else {
                    sh.set_cell(lcell, empty_cell);
                }
            } else {
                sh.set_cell(lcell, Cell { value: Value::text(new_text.as_str()), formula: None, style });
            }
            cx.touch(lsi, lcell);
        }
        Ok(Json::Null)
    })?;

    Ok(json!({"id": ctrl_id, "name": ctrl_name, "text": new_text}))
}

/// Runs after a commit's initial recalculation: syncs `SheetControl.text` from any edited
/// `linked_cell`s, then executes matching `VbaEventBinding`s (bounded by [`MAX_VBA_DEPTH`]).
pub(crate) fn after_commit_changes(
    wb: &mut Workbook,
    calc: &mut Calc,
    changed_cells: &[Key],
    explicit_controls: &[(usize, String, Option<usize>)],
    depth: usize,
) {
    if depth >= MAX_VBA_DEPTH {
        return;
    }

    let mut fired_controls: Vec<(usize, String)> = Vec::new();
    for (si, name, _) in explicit_controls {
        if !fired_controls.iter().any(|(s, n)| *s == *si && n.eq_ignore_ascii_case(name)) {
            fired_controls.push((*si, name.clone()));
        }
    }

    // Two-way sync: any control whose `linked_cell` was modified updates its `.text` and fires `<Control>_Change`.
    if !changed_cells.is_empty() {
        let mut updates: Vec<(usize, usize, String, String)> = Vec::new();
        for (ctrl_si, sh) in wb.sheets.iter().enumerate() {
            for (ctrl_idx, ctrl) in sh.controls.iter().enumerate() {
                let explicitly_edited =
                    explicit_controls.iter().any(|(s, _, idx)| *s == ctrl_si && *idx == Some(ctrl_idx));
                let Some((lsi, lcell)) = resolve_linked_cell(wb, ctrl_si, ctrl.linked_cell.as_deref()) else {
                    continue;
                };
                if changed_cells.contains(&(lsi, lcell)) {
                    let next_text = cell_to_control_text(wb, lsi, lcell);
                    updates.push((ctrl_si, ctrl_idx, ctrl.name.clone(), if explicitly_edited { ctrl.text.clone() } else { next_text }));
                }
            }
        }
        for (ctrl_si, ctrl_idx, ctrl_name, next_text) in updates {
            if let Some(ctrl) = wb.sheet_mut(ctrl_si).and_then(|s| s.controls.get_mut(ctrl_idx))
                && ctrl.text != next_text
            {
                ctrl.text = next_text;
            }
            if !fired_controls.iter().any(|(s, n)| *s == ctrl_si && n.eq_ignore_ascii_case(&ctrl_name)) {
                fired_controls.push((ctrl_si, ctrl_name));
            }
        }
    }

    if wb.vba_bindings.is_empty() {
        return;
    }

    let bindings = wb.vba_bindings.clone();
    let mut dirty_sheets: Vec<usize> = Vec::new();

    for binding in &bindings {
        match &binding.trigger {
            VbaEventTrigger::ControlChange { sheet_code_name, control_name } => {
                let Some(host_si) = wb.sheet_by_code_name(sheet_code_name) else { continue };
                if fired_controls.iter().any(|(si, cn)| *si == host_si && cn.eq_ignore_ascii_case(control_name)) {
                    for action in &binding.actions {
                        if let Some(tsi) = apply_vba_autofilter_action(wb, host_si, None, action)
                            && !dirty_sheets.contains(&tsi)
                        {
                            dirty_sheets.push(tsi);
                        }
                    }
                }
            }
            VbaEventTrigger::WorksheetChange { sheet_code_name, target_range } => {
                let Some(host_si) = wb.sheet_by_code_name(sheet_code_name) else { continue };
                let matched = changed_cells
                    .iter()
                    .find(|(si, c)| *si == host_si && target_range.is_none_or(|r| r.contains(*c)))
                    .map(|(_, c)| *c);
                if let Some(target_cell) = matched {
                    for action in &binding.actions {
                        if let Some(tsi) = apply_vba_autofilter_action(wb, host_si, Some(target_cell), action)
                            && !dirty_sheets.contains(&tsi)
                        {
                            dirty_sheets.push(tsi);
                        }
                    }
                }
            }
        }
    }

    if !dirty_sheets.is_empty() {
        for si in dirty_sheets {
            crate::cmd::data::apply_filter(wb, si);
        }
        calc.visibility_changed(wb);
    }
}

fn eval_vba_text(wb: &Workbook, host_sheet: usize, target_cell: Option<CellRef>, atoms: &[VbaTextAtom]) -> String {
    let mut out = String::new();
    for atom in atoms {
        match atom {
            VbaTextAtom::Literal(s) => out.push_str(s),
            VbaTextAtom::Cell(c) => out.push_str(&cell_to_control_text(wb, host_sheet, *c)),
            VbaTextAtom::ControlText(name) => {
                if let Some(sh) = wb.sheet(host_sheet)
                    && let Some(ctrl) = sh.controls.iter().find(|c| c.name.eq_ignore_ascii_case(name))
                {
                    out.push_str(&ctrl.text);
                }
            }
            VbaTextAtom::TargetText => {
                if let Some(c) = target_cell {
                    out.push_str(&cell_to_control_text(wb, host_sheet, c));
                }
            }
        }
    }
    out
}

fn parse_vba_criterion_pair(s: &str) -> (String, String) {
    for prefix in ["<>", ">=", "<=", ">", "<", "="] {
        if let Some(rest) = s.strip_prefix(prefix) {
            return (prefix.to_string(), rest.to_string());
        }
    }
    ("=".to_string(), s.to_string())
}

fn build_vba_criterion(
    wb: &Workbook,
    host_sheet: usize,
    target_cell: Option<CellRef>,
    action: &VbaAutoFilterAction,
) -> Option<FilterCriterion> {
    let c1_atoms = action.criteria1.as_ref()?;
    let s1 = eval_vba_text(wb, host_sheet, target_cell, c1_atoms);
    if (s1.is_empty() || s1 == "=") && action.criteria2.is_none() {
        return Some(FilterCriterion::Values { values: Vec::new(), blanks: true });
    }
    let a = parse_vba_criterion_pair(&s1);
    let b = action.criteria2.as_ref().map(|c2| parse_vba_criterion_pair(&eval_vba_text(wb, host_sheet, target_cell, c2)));
    let and = b.is_some() && action.op != VbaFilterOp::Or;
    Some(FilterCriterion::Custom { a, b, and })
}

fn apply_vba_autofilter_action(
    wb: &mut Workbook,
    host_sheet: usize,
    target_cell: Option<CellRef>,
    action: &VbaAutoFilterAction,
) -> Option<usize> {
    let crit = build_vba_criterion(wb, host_sheet, target_cell, action);
    let preferred_sheet = if action.use_active_sheet { wb.active_sheet } else { host_sheet };

    match &action.target {
        VbaAutoFilterTarget::TableName(tname) => {
            let found = wb
                .sheet(preferred_sheet)
                .and_then(|sh| sh.tables.iter().position(|t| t.name.eq_ignore_ascii_case(tname)).map(|ti| (preferred_sheet, ti)))
                .or_else(|| {
                    wb.sheet(host_sheet)
                        .and_then(|sh| sh.tables.iter().position(|t| t.name.eq_ignore_ascii_case(tname)).map(|ti| (host_sheet, ti)))
                })
                .or_else(|| wb.table(tname))?;
            let (tsi, ti) = found;
            let t = wb.sheet_mut(tsi)?.tables.get_mut(ti)?;
            apply_criterion_to_vec(&mut t.filter, t.range.width(), action.field, crit)?;
            Some(tsi)
        }
        VbaAutoFilterTarget::TableIndex(ti) => {
            let tsi = if wb.sheet(preferred_sheet).is_some_and(|sh| *ti < sh.tables.len()) {
                preferred_sheet
            } else if wb.sheet(host_sheet).is_some_and(|sh| *ti < sh.tables.len()) {
                host_sheet
            } else {
                return None;
            };
            let t = wb.sheet_mut(tsi)?.tables.get_mut(*ti)?;
            apply_criterion_to_vec(&mut t.filter, t.range.width(), action.field, crit)?;
            Some(tsi)
        }
        VbaAutoFilterTarget::Range(r) => {
            let tsi = host_sheet;
            if let Some(ti) = wb.sheet(tsi).and_then(|sh| sh.tables.iter().position(|t| t.range.contains(r.start))) {
                let t = wb.sheet_mut(tsi)?.tables.get_mut(ti)?;
                let base_shift = r.start.col.saturating_sub(t.range.start.col);
                let adjusted_field = action.field.map(|f| f.saturating_add(base_shift));
                apply_criterion_to_vec(&mut t.filter, t.range.width(), adjusted_field, crit)?;
                return Some(tsi);
            }
            let effective_range = wb.sheet(tsi).map(|sh| {
                if r.is_single() {
                    current_region(sh, r.start)
                } else {
                    *r
                }
            })?;
            let sh = wb.sheet_mut(tsi)?;
            let af = sh.autofilter.get_or_insert_with(|| AutoFilter { range: effective_range, criteria: Vec::new() });
            let base_shift = r.start.col.saturating_sub(af.range.start.col);
            let adjusted_field = action.field.map(|f| f.saturating_add(base_shift));
            apply_criterion_to_vec(&mut af.criteria, af.range.width(), adjusted_field, crit)?;
            Some(tsi)
        }
        VbaAutoFilterTarget::SheetAutoFilter => {
            let tsi = host_sheet;
            let sh = wb.sheet_mut(tsi)?;
            if let Some(af) = sh.autofilter.as_mut() {
                apply_criterion_to_vec(&mut af.criteria, af.range.width(), action.field, crit)?;
                return Some(tsi);
            }
            if let Some(t) = sh.tables.first_mut() {
                apply_criterion_to_vec(&mut t.filter, t.range.width(), action.field, crit)?;
                return Some(tsi);
            }
            None
        }
    }
}

fn apply_criterion_to_vec(
    criteria: &mut Vec<(u32, FilterCriterion)>,
    width: u32,
    field: Option<u32>,
    crit: Option<FilterCriterion>,
) -> Option<()> {
    let Some(field_1based) = field else {
        criteria.clear();
        return Some(());
    };
    let off = field_1based.checked_sub(1)?;
    if off >= width {
        return None;
    }
    criteria.retain(|(o, _)| *o != off);
    if let Some(c) = crit {
        criteria.push((off, c));
    }
    Some(())
}
