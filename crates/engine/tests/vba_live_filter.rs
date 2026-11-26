//! Integration tests for unified `Table.filter` / `Sheet.autofilter`, `control.setText` coalesced
//! undo, two-way `linked_cell` <-> `SheetControl.text` synchronization, `.AutoFilter` VBA event
//! execution, structural control adjustments, and `BANG GIA 16.11.xlsm` live filter performance.

use gridcraft_core::{CellRef, Value};
use gridcraft_engine::Session;
use gridcraft_xlsx::testing::synthetic_search_xlsm;
use serde_json::json;

fn open_synthetic() -> Session {
    let mut s = Session::new();
    let bytes = synthetic_search_xlsm(None, None);
    let b64 = gridcraft_engine::io::base64_encode(&bytes);
    let res = s.execute("file.open", json!({"name": "search.xlsm", "base64": b64})).unwrap();
    assert_eq!(res["warnings"], json!([]), "expected zero open warnings: {res}");
    s
}

#[test]
fn control_set_text_filters_live_coalesces_undo_and_syncs_two_ways_with_linked_cell() {
    let mut s = open_synthetic();

    // Initially row 8 (0-based 7) was saved hidden by filter in the file; rows 8..=10 are visible.
    {
        let sh = s.doc().unwrap().wb.sheet(0).unwrap();
        assert!(sh.is_row_hidden(7));
        assert!(!sh.is_row_hidden(8));
        assert!(!sh.is_row_hidden(9));
        assert!(!sh.is_row_hidden(10));
    }

    let tb2_id = s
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

    // Simulate 4 consecutive keystrokes in one focus session: "i", "ip", "iph", "iphone".
    for (i, typed) in ["i", "ip", "iph", "iphone"].iter().enumerate() {
        s.execute("control.setText", json!({"id": tb2_id, "text": typed, "coalesce": i > 0})).unwrap();
    }

    {
        let sh = s.doc().unwrap().wb.sheet(0).unwrap();
        assert_eq!(sh.value(CellRef::parse("B3").unwrap()), Value::text("iphone"));
        let tb2 = sh.controls.iter().find(|c| c.id == tb2_id).unwrap();
        assert_eq!(tb2.text, "iphone");
        // Row 8 ("iPhone 15 Pro Max", 0-based 7) and Row 10 ("Ốp lưng iPhone Silicon", 0-based 9) match!
        // Row 9 ("Samsung Galaxy S24", 0-based 8) and Row 11 ("Tai nghe AirPods Pro", 0-based 10) are hidden!
        assert!(!sh.is_row_hidden(7), "iPhone 15 Pro Max should unhide when matching");
        assert!(sh.is_row_hidden(8), "Samsung should be filtered out");
        assert!(!sh.is_row_hidden(9), "Ốp lưng iPhone Silicon should match");
        assert!(sh.is_row_hidden(10), "AirPods should be filtered out");
    }

    // A SINGLE Undo restores the state prior to all 4 coalesced keystrokes!
    s.execute("edit.undo", json!({})).unwrap();
    {
        let sh = s.doc().unwrap().wb.sheet(0).unwrap();
        assert_eq!(sh.value(CellRef::parse("B3").unwrap()), Value::text(""));
        let tb2 = sh.controls.iter().find(|c| c.id == tb2_id).unwrap();
        assert_eq!(tb2.text, "");
        assert!(sh.is_row_hidden(7), "undo restores initial hidden state of row 8");
        assert!(!sh.is_row_hidden(8));
    }

    // Direct cell edit on B3 ("ốp lưng" - Vietnamese Unicode case-insensitive) syncs TextBox2.text AND filters!
    s.execute("cell.set", json!({"cell": "B3", "input": "ốp lưng"})).unwrap();
    {
        let sh = s.doc().unwrap().wb.sheet(0).unwrap();
        let tb2 = sh.controls.iter().find(|c| c.id == tb2_id).unwrap();
        assert_eq!(tb2.text, "ốp lưng");
        assert!(sh.is_row_hidden(7));
        assert!(sh.is_row_hidden(8));
        assert!(!sh.is_row_hidden(9), "Ốp lưng iPhone Silicon matches Unicode substring");
        assert!(sh.is_row_hidden(10));
    }

    // Clearing B3 via edit.clearContents clears TextBox2.text AND unhides all filtered rows (including row 8)!
    s.execute("edit.clearContents", json!({"range": "B3"})).unwrap();
    {
        let sh = s.doc().unwrap().wb.sheet(0).unwrap();
        let tb2 = sh.controls.iter().find(|c| c.id == tb2_id).unwrap();
        assert_eq!(tb2.text, "");
        for r in 7..=10 {
            assert!(!sh.is_row_hidden(r), "row {r} should be visible when search is cleared");
        }
    }
}

#[test]
fn table_filter_never_hides_totals_row_and_preserves_manual_hidden_rows() {
    let mut s = Session::new();
    s.new_workbook();
    s.execute(
        "range.setValues",
        json!({
            "range": "A1",
            "values": [
                ["Item", "Price"],
                ["Apple", 10],
                ["Banana", 20],
                ["Apricot", 30]
            ]
        }),
    )
    .unwrap();
    s.execute("insert.table", json!({"range": "A1:B4", "header": true})).unwrap();
    s.execute("selection.set", json!({"cell": "A2"})).unwrap();
    s.execute("table.totalRow", json!({"on": true})).unwrap();

    // Totals row is now row 5 (0-based row 4). Manually hide row 2 ("Apple", 0-based row 1).
    s.execute("home.hideRows", json!({"rows": "2:2"})).unwrap();
    assert_eq!(s.execute("cell.get", json!({"cell": "B5"})).unwrap()["value"], json!(50.0));

    // Filter Item starting with "Ap" ("Apple" + "Apricot"):
    s.execute("selection.set", json!({"cell": "A1"})).unwrap();
    s.execute("data.filterBy", json!({"column": "A", "custom": {"op": "=", "value": "ap*"}})).unwrap();
    {
        let sh = s.doc().unwrap().wb.sheet(0).unwrap();
        // Row 1 ("Apple") was manually hidden -> stays hidden with manual_hidden = true.
        assert!(sh.is_row_hidden(1));
        assert!(sh.rows.get(&1).unwrap().manual_hidden);
        // Row 2 ("Banana") filtered out -> hidden = true, filtered = true.
        assert!(sh.is_row_hidden(2));
        assert!(sh.rows.get(&2).unwrap().filtered);
        // Row 3 ("Apricot") matches -> visible!
        assert!(!sh.is_row_hidden(3));
        // Row 4 (Totals row) NEVER hidden!
        assert!(!sh.is_row_hidden(4), "table totals_row must never be hidden by filter");
    }
    // SUBTOTAL(109, [Price]) in B5 ignores both manually hidden Apple (10) and filtered Banana (20) -> 30!
    assert_eq!(s.execute("cell.get", json!({"cell": "B5"})).unwrap()["value"], json!(30.0));

    // Unhiding rows 2:3 manually reveals manually-hidden Apple (row 1), while filtered Banana (row 2) stays hidden!
    s.execute("home.unhideRows", json!({"rows": "2:3"})).unwrap();
    {
        let sh = s.doc().unwrap().wb.sheet(0).unwrap();
        assert!(!sh.is_row_hidden(1), "manually hidden row is unhidden by home.unhideRows");
        assert!(sh.is_row_hidden(2), "filtered row must remain hidden across home.unhideRows");
    }
    assert_eq!(s.execute("cell.get", json!({"cell": "B5"})).unwrap()["value"], json!(40.0));

    // Re-hide Apple manually, then turn off table filter button (`table.headerRow` on=false):
    // turning off filter buttons clears `t.filter`, unhides Banana, and keeps manually-hidden Apple hidden!
    s.execute("home.hideRows", json!({"rows": "2:2"})).unwrap();
    s.execute("selection.set", json!({"cell": "A2"})).unwrap();
    s.execute("table.headerRow", json!({"on": false})).unwrap();
    {
        let sh = s.doc().unwrap().wb.sheet(0).unwrap();
        assert!(sh.is_row_hidden(1), "manually hidden row stays hidden when filterButton turned off");
        assert!(!sh.is_row_hidden(2), "filtered row unhides when filterButton turned off");
        assert!(!sh.is_row_hidden(4));
    }
    assert_eq!(s.execute("cell.get", json!({"cell": "B5"})).unwrap()["value"], json!(50.0));

    // Unhiding row 2 reveals Apple and updates SUBTOTAL(109) to 60!
    s.execute("home.unhideRows", json!({"rows": "2:2"})).unwrap();
    assert!(!s.doc().unwrap().wb.sheet(0).unwrap().is_row_hidden(1));
    assert_eq!(s.execute("cell.get", json!({"cell": "B5"})).unwrap()["value"], json!(60.0));
}

#[test]
fn sheet_duplicate_clears_controls_and_row_shifts_adjust_control_anchors_and_linked_cell() {
    let mut s = open_synthetic();

    // Insert 2 rows at row 2 (before B3 and inside TextBox2's start row): B3 shifts to B5!
    s.execute("home.insertRows", json!({"rows": "2:3"})).unwrap();
    {
        let sh = s.doc().unwrap().wb.sheet(0).unwrap();
        let tb2 = sh.controls.iter().find(|c| c.name == "TextBox2").unwrap();
        assert_eq!(tb2.linked_cell.as_deref(), Some("B5"));
        assert_eq!(tb2.anchor.cell.row, 3);
    }

    // Duplicate sheet 0: copy must clear `code_name` and `controls`.
    s.execute("sheet.move", json!({"sheet": 0, "to": 1, "copy": true})).unwrap();
    {
        let copy_sh = s.doc().unwrap().wb.sheet(1).unwrap();
        assert!(copy_sh.code_name.is_none());
        assert!(copy_sh.controls.is_empty());
        let orig_sh = s.doc().unwrap().wb.sheet(0).unwrap();
        assert_eq!(orig_sh.code_name.as_deref(), Some("Sheet1"));
        assert_eq!(orig_sh.controls.len(), 2);
    }
}

#[test]
#[allow(clippy::disallowed_methods)]
fn real_bang_gia_16_11_xlsm_live_filter_is_fast_and_accurate() {
    let path = std::path::Path::new("/home/long/Downloads/BANG GIA 16.11.xlsm");
    if !path.exists() {
        return;
    }
    let mut s = Session::new();
    let res = s.execute("file.open", json!({"path": path.to_str().unwrap()})).unwrap();
    let warnings = res["warnings"].as_array().cloned().unwrap_or_default();
    assert!(
        !warnings.iter().any(|w| w.as_str().is_some_and(|m| m.contains("macros") || m.contains("form controls"))),
        "unexpected warnings on BANG GIA 16.11.xlsm: {warnings:?}"
    );

    let tb2_id = s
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

    let t0 = std::time::Instant::now();
    s.execute("control.setText", json!({"id": tb2_id, "text": "pipeta", "coalesce": false})).unwrap();
    let elapsed_filter = t0.elapsed();

    {
        let sh = s.doc().unwrap().wb.sheet(0).unwrap();
        let table = &sh.tables[0];
        let dr = table.data_range().unwrap();
        let visible_count = (dr.start.row..=dr.end.row).filter(|&r| !sh.is_row_hidden(r)).count();
        assert!(
            visible_count > 0 && visible_count < (dr.height() as usize),
            "expected subset of rows visible for 'pipeta', got {visible_count}"
        );
        // Calculated column D8.. must retain valid numbers (not recalculated unnecessarily or broken).
        assert!(matches!(sh.value(CellRef::new(dr.start.row, 3)), Value::Number(_)));
    }

    let t1 = std::time::Instant::now();
    s.execute("control.setText", json!({"id": tb2_id, "text": "", "coalesce": true})).unwrap();
    let elapsed_clear = t1.elapsed();

    {
        let sh = s.doc().unwrap().wb.sheet(0).unwrap();
        // Initially hidden row 8 (0-based row 7) must unhide when filter is cleared!
        assert!(!sh.is_row_hidden(7), "row 8 (0-based 7) must unhide when search is cleared");
    }

    eprintln!(
        "[BANG GIA 16.11.xlsm] 19,438-row live filter timing: filter('pipeta')={:?}, clear('')={:?}",
        elapsed_filter, elapsed_clear
    );
    assert!(
        elapsed_filter.as_millis() < 500 && elapsed_clear.as_millis() < 500,
        "19,438-row filter took too long: filter={elapsed_filter:?}, clear={elapsed_clear:?}"
    );
}
