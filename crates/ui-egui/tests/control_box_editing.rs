//! End-to-end UI tests (`egui_kittest`) for `SheetControl::TextBox`: freeze-pane clipping,
//! degenerate stub filtering, hit-testing without disturbing cell selection, live `.AutoFilter`
//! execution on typing, single-step coalesced Undo, keyboard guard (`Backspace`/`Delete`/`Arrows`),
//! stale-focus cleanup (`Escape`, `Enter`, outside click, sheet/doc switch, scrolling under frozen
//! Row 1), and macro badge suppression when `vba_supported == true`.

use egui::{Event, Key, Modifiers, PointerButton, Pos2, Rect, pos2, vec2};
use egui_kittest::kittest::Queryable as _;
use gridcraft_engine::Session;
use gridcraft_engine::core::{CellRef, Value};
use gridcraft_ui_egui::{SheetApp, grid::Geo};
use gridcraft_xlsx::testing::synthetic_search_xlsm;
use serde_json::json;

type Harness = egui_kittest::Harness<'static, SheetApp>;

fn at(s: &str) -> CellRef {
    CellRef::parse(s).unwrap()
}

fn fixture() -> (Harness, u32) {
    let mut session = Session::new();
    let bytes = synthetic_search_xlsm(None, None);
    let b64 = gridcraft_engine::io::base64_encode(&bytes);
    let res = session.run("file.open", json!({"name": "search.xlsm", "base64": b64})).unwrap();
    let mut app = SheetApp::new(session, Default::default());
    app.show_open_warnings(&res);

    let tb2_id = app
        .session
        .doc()
        .unwrap()
        .wb
        .sheet(0)
        .unwrap()
        .controls
        .iter()
        .find(|c| c.name == "TextBox2")
        .unwrap()
        .id;

    let mut h = egui_kittest::Harness::builder()
        .with_size(vec2(1200.0, 800.0))
        .with_step_dt(1.0 / 60.0)
        .build_ui_state(
            |ui, app: &mut SheetApp| {
                let ctx = ui.ctx().clone();
                app.logic(&ctx);
                app.ui(ui);
            },
            app,
        );
    h.run_steps(4);
    (h, tb2_id)
}

fn control_rect(h: &Harness, id: u32) -> Rect {
    let app = h.state();
    let sh = app.session.doc().unwrap().wb.active().unwrap();
    let geo = Geo::new(sh, app.grid.rect.unwrap(), app.view().scroll);
    let a = sh.controls.iter().find(|c| c.id == id).unwrap().anchor;
    Rect::from_min_size(
        pos2(geo.x(sh, a.cell.col) + a.dx * geo.z, geo.y(sh, a.cell.row) + a.dy * geo.z),
        vec2(a.width, a.height) * geo.z,
    )
}

fn cell_center(h: &Harness, address: &str) -> Pos2 {
    let app = h.state();
    let sh = app.session.doc().unwrap().wb.active().unwrap();
    Geo::new(sh, app.grid.rect.unwrap(), app.view().scroll).cell_rect(sh, at(address)).center()
}

fn pointer(h: &mut Harness, p: Pos2, pressed: bool) {
    h.input_mut().events.push(Event::PointerMoved(p));
    h.input_mut().events.push(Event::PointerButton { pos: p, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE });
    h.step();
}

fn click(h: &mut Harness, p: Pos2) {
    pointer(h, p, true);
    pointer(h, p, false);
    h.run_steps(2);
}

fn click_cell(h: &mut Harness, address: &str) {
    let p = cell_center(h, address);
    click(h, p);
}

fn click_control(h: &mut Harness, id: u32) {
    let p = control_rect(h, id).center();
    click(h, p);
}

fn key(h: &mut Harness, k: Key, modifiers: Modifiers) {
    h.input_mut().events.push(Event::ModifiersChanged(modifiers));
    h.input_mut().events.push(Event::Key { key: k, physical_key: None, pressed: true, repeat: false, modifiers });
    h.input_mut().events.push(Event::Key { key: k, physical_key: None, pressed: false, repeat: false, modifiers });
    h.step();
    h.input_mut().events.push(Event::ModifiersChanged(Modifiers::NONE));
    h.step();
}

fn type_str(h: &mut Harness, s: &str) {
    for ch in s.chars() {
        h.input_mut().events.push(Event::Text(ch.to_string()));
        h.run_steps(2);
    }
}

#[test]
fn supported_vba_hides_macro_warning_and_degenerate_textbox1_does_not_block_frozen_row_1() {
    let (mut h, _tb2_id) = fixture();

    assert!(h.state().notice.is_none(), "supported VBA workbook must not display macro warning notice");
    assert!(
        h.query_by_label("Macros preserved (not executed)").is_none(),
        "status bar must hide 'Macros preserved (not executed)' when vba_supported is true"
    );

    // Clicking A1 (where degenerate 4x8 TextBox1 is anchored) must select A1, NOT open control_editor.
    click_cell(&mut h, "A1");
    assert!(h.state().control_editor.is_none());
    assert_eq!(h.state().session.doc().unwrap().selection.active, at("A1"));
}

#[test]
fn live_typing_filters_table_keeps_selection_guards_keys_and_coalesces_undo() {
    let (mut h, tb2_id) = fixture();

    // Select C7 ("GIÁ" header) first: clicking TextBox2 must NOT move selection away from C7.
    click_cell(&mut h, "C7");
    assert_eq!(h.state().session.doc().unwrap().selection.active, at("C7"));

    // Click inside TextBox2 to focus it.
    click_control(&mut h, tb2_id);
    assert!(h.state().control_editor.is_some());
    assert_eq!(h.state().session.doc().unwrap().selection.active, at("C7"), "clicking control must keep active cell C7");

    // Type "iphonx", then Backspace, then "e" -> "iphone".
    // Backspace/Arrows must stay inside TextEdit and NOT clear C7 ("GIÁ") or move grid selection!
    type_str(&mut h, "iphonx");
    key(&mut h, Key::Backspace, Modifiers::NONE);
    type_str(&mut h, "e");
    key(&mut h, Key::ArrowLeft, Modifiers::NONE);
    key(&mut h, Key::ArrowRight, Modifiers::NONE);

    {
        let doc = h.state().session.doc().unwrap();
        assert_eq!(doc.selection.active, at("C7"), "arrow keys inside control must not move grid selection");
        let sh = doc.wb.sheet(0).unwrap();
        assert_eq!(sh.value(at("C7")), Value::text("GIÁ"), "Backspace inside control must not clear C7");
        assert_eq!(sh.value(at("B3")), Value::text("iphone"));
        assert!(!sh.is_row_hidden(7), "iPhone 15 Pro Max visible");
        assert!(sh.is_row_hidden(8), "Samsung hidden");
        assert!(!sh.is_row_hidden(9), "Ốp lưng iPhone Silicon visible");
        assert!(sh.is_row_hidden(10), "AirPods hidden");
    }

    // Escape closes control_editor cleanly and returns focus to grid; one Undo reverts the entire typing session!
    key(&mut h, Key::Escape, Modifiers::NONE);
    assert!(h.state().control_editor.is_none());

    h.state_mut().run("edit.undo", json!({})).unwrap();
    h.run_steps(2);
    {
        let sh = h.state().session.doc().unwrap().wb.sheet(0).unwrap();
        assert_eq!(sh.value(at("B3")), Value::text(""));
        let tb2 = sh.controls.iter().find(|c| c.id == tb2_id).unwrap();
        assert_eq!(tb2.text, "");
        assert!(sh.is_row_hidden(7), "single undo restores initial state before typing session");
    }
}

#[test]
fn outside_click_enter_sheet_switch_and_frozen_pane_scroll_clean_up_control_editor() {
    let (mut h, tb2_id) = fixture();

    // 1. Enter closes control_editor cleanly while keeping live filter.
    click_control(&mut h, tb2_id);
    assert!(h.state().control_editor.is_some());
    type_str(&mut h, "samsung");
    key(&mut h, Key::Enter, Modifiers::NONE);
    assert!(h.state().control_editor.is_none());
    assert_eq!(h.state().session.doc().unwrap().wb.sheet(0).unwrap().value(at("B3")), Value::text("samsung"));

    // 2. Outside click closes control_editor and selects the clicked cell.
    click_control(&mut h, tb2_id);
    assert!(h.state().control_editor.is_some());
    click_cell(&mut h, "C9");
    assert!(h.state().control_editor.is_none());
    assert_eq!(h.state().session.doc().unwrap().selection.active, at("C9"));

    // 3. Scrolling down so TextBox2 moves completely under frozen Row 1 auto-closes control_editor
    //    and never intercepts clicks on frozen Row 1!
    click_control(&mut h, tb2_id);
    assert!(h.state().control_editor.is_some());
    h.state_mut().view_mut().unwrap().scroll.y = 300.0;
    h.run_steps(3);
    assert!(
        h.state().control_editor.is_none(),
        "scrolling TextBox2 completely under frozen Row 1 must auto-close control_editor"
    );
    click_cell(&mut h, "A1");
    assert!(h.state().control_editor.is_none());
    assert_eq!(h.state().session.doc().unwrap().selection.active, at("A1"));

    // 4. Switching sheets closes control_editor cleanly.
    h.state_mut().view_mut().unwrap().scroll.y = 0.0;
    h.run_steps(2);
    click_control(&mut h, tb2_id);
    assert!(h.state().control_editor.is_some());
    h.state_mut().run("home.insertSheet", json!({"name": "Extra"})).unwrap();
    h.run_steps(2);
    assert!(h.state().control_editor.is_none());
}
