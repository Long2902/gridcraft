//! UI tests for Histogram bin width pane, Pivot numeric range grouping dialog, and Auto-Updater UI.

use std::sync::{Arc, Mutex, mpsc};

use egui::{Event, Key, Modifiers, accesskit::Role, vec2};
use egui_kittest::kittest::Queryable as _;
use gridcraft_engine::Session;
use gridcraft_ui_egui::updater::{InstallKind, UpdateEvent, UpdateInfo, UpdateStatus, UpdaterService};
use gridcraft_ui_egui::{Services, SheetApp};
use serde_json::json;

type Harness = egui_kittest::Harness<'static, SheetApp>;

fn harness(session: Session, services: Services) -> Harness {
    let mut h = egui_kittest::Harness::builder().with_size(vec2(1200.0, 800.0)).build_ui_state(
        |ui, app: &mut SheetApp| {
            let ctx = ui.ctx().clone();
            app.logic(&ctx);
            app.ui(ui);
        },
        SheetApp::new(session, services),
    );
    h.run_steps(4);
    h
}

fn mock_info() -> UpdateInfo {
    UpdateInfo {
        current_version: "0.9.0".into(),
        latest_version: "0.9.5".into(),
        release_url: "https://github.com/Long2902/gridcraft/releases/tag/v0.9.5".into(),
        release_notes: "Fixes".into(),
        asset_name: Some("gridcraft-0.9.5-windows-x64.msi".into()),
        asset_url: Some("https://github.com/Long2902/gridcraft/releases/download/v0.9.5/gridcraft-0.9.5-windows-x64.msi".into()),
        checksums_url: Some("https://github.com/Long2902/gridcraft/releases/download/v0.9.5/SHA256SUMS.txt".into()),
        expected_sha256: Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into()),
        asset_size: Some(1024),
        install_kind: InstallKind::WindowsMsi,
    }
}

#[test]
fn histogram_bins_pane_sets_and_resets_bin_width() {
    let mut session = Session::new();
    session.new_workbook();
    session.execute("range.setValues", json!({"range": "A1", "values": [["Score"], [1], [5], [9], [12]]})).unwrap();
    let res = session.execute("insert.chart", json!({"type": "histogram", "range": "A1:A5", "at": "D2"})).unwrap();
    let id = res["chart"].as_u64().unwrap() as u32;

    let mut h = harness(session, Services::default());
    h.state_mut().selected_chart = Some(id);
    h.state_mut().grid.pane = Some("formatChart".into());
    h.run_steps(3);

    // "Bins" section is open by default for Histogram charts.
    assert!(h.query_by_label("Bin width:").is_some());
    let field = h.get_all_by_role(Role::TextInput).map(|n| n.rect()).find(|r| r.left() > 850.0).unwrap();
    h.input_mut().events.push(Event::PointerMoved(field.center()));
    h.run_steps(1);
    h.get_all_by_role(Role::TextInput).find(|n| n.rect() == field).unwrap().click();
    h.run_steps(2);
    h.key_press_modifiers(Modifiers::COMMAND, Key::A);
    h.run_steps(1);
    for c in "5".chars() {
        h.input_mut().events.push(Event::Text(c.to_string()));
        h.run_steps(2);
    }
    h.key_press(Key::Enter);
    h.run_steps(2);
    let bw = h.state().session.active().unwrap().wb.active().unwrap().charts[0].bin_width;
    assert_eq!(bw, Some(5.0));

    // Clicking "Auto" while focused on an invalid partial draft resets cleanly without firing an error alert.
    h.get_all_by_role(Role::TextInput).find(|n| n.rect() == field).unwrap().click();
    h.run_steps(2);
    h.key_press_modifiers(Modifiers::COMMAND, Key::A);
    h.run_steps(1);
    for c in "abc".chars() {
        h.input_mut().events.push(Event::Text(c.to_string()));
        h.run_steps(1);
    }
    h.get_by_role_and_label(Role::Button, "Auto").click();
    h.run_steps(2);
    assert!(h.state().message.is_none(), "clicking Auto must not trigger an error alert for partial draft");
    let bw = h.state().session.active().unwrap().wb.active().unwrap().charts[0].bin_width;
    assert_eq!(bw, None);
}

#[test]
fn pivot_group_dialog_prefills_applies_and_ungroups() {
    let mut session = Session::new();
    session.new_workbook();
    session.execute("range.setValues", json!({"range": "A1", "values": [["Age", "Pay"], [20, 100], [30, 200], [60, 300]]})).unwrap();
    session.execute("insert.pivotTable", json!({"source": "A1:B4", "rows": ["Age"], "values": ["Pay"]})).unwrap();

    let mut h = harness(session, Services::default());
    h.state_mut().open_dialog("pivotGroup", json!({"field": "Age"}));
    h.run_steps(3);
    assert_eq!(h.state().dialog.as_ref().map(|d| d.name()), Some("pivotGroup"));
    assert_eq!(h.state().dialog.as_ref().unwrap().values["start"], "20");
    assert_eq!(h.state().dialog.as_ref().unwrap().values["end"], "60");

    // Set 25..60 step 35 and click OK.
    {
        let d = h.state_mut().dialog.as_mut().unwrap();
        d.values.insert("start".into(), json!("25"));
        d.values.insert("end".into(), json!("60"));
        d.values.insert("step".into(), json!("35"));
    }
    h.run_steps(2);
    h.get_by_role_and_label(Role::Button, "   OK   ").click();
    h.run_steps(3);
    assert!(h.state().dialog.is_none());
    let ng = h.state().session.active().unwrap().wb.active().unwrap().pivots[0].rows[0].num_group;
    assert_eq!(ng, Some(gridcraft_engine::model::PivotNumGroup { start: 25.0, end: 60.0, step: 35.0 }));

    // Reopen and click Ungroup.
    h.state_mut().open_dialog("pivotGroup", json!({"field": "Age"}));
    h.run_steps(2);
    h.get_by_role_and_label(Role::Button, " Ungroup ").click();
    h.run_steps(3);
    assert!(h.state().dialog.is_none());
    assert_eq!(h.state().session.active().unwrap().wb.active().unwrap().pivots[0].rows[0].num_group, None);
}

#[test]
fn updater_banner_absent_by_default_and_guards_unsaved_changes_when_wired() {
    // 1. Default Services::default() never shows update banner or controls.
    let mut session = Session::new();
    session.new_workbook();
    let mut h_default = harness(session, Services::default());
    h_default.state_mut().update_ui.status = UpdateStatus::Available(mock_info());
    h_default.run_steps(2);
    assert!(h_default.query_by_label("Download & Update").is_none());
    h_default.state_mut().open_dialog("about", json!({}));
    h_default.run_steps(2);
    assert!(h_default.query_by_label("Check for Updates").is_none());

    // 2. Wired updater service: banner survives show_open_warnings and guards dirty workbooks.
    let installed = Arc::new(Mutex::new(Vec::<String>::new()));
    let cap = installed.clone();
    let svc = UpdaterService {
        current_version: "0.9.0".into(),
        check: Box::new(|_| {
            let (tx, rx) = mpsc::channel();
            let _ = tx.send(UpdateEvent::Available(mock_info()));
            rx
        }),
        download: Box::new(|info, _| {
            let (tx, rx) = mpsc::channel();
            let _ = tx.send(UpdateEvent::ReadyToInstall { info, file_path: "/tmp/mock.msi".into() });
            rx
        }),
        install: Box::new(move |_info, path| {
            cap.lock().unwrap().push(path.to_string());
            Ok(())
        }),
    };
    let mut session = Session::new();
    session.new_workbook();
    // Make the workbook dirty so the unsaved-changes guard engages!
    session.execute("cell.set", json!({"cell": "A1", "input": "42"})).unwrap();
    let mut h = harness(session, Services { updater: Some(svc), ..Default::default() });
    h.state_mut().update_ui.trigger_startup_check();
    h.run_steps(4);

    // Banner is visible AND survives show_open_warnings({}) clearing app.notice.
    assert!(h.query_by_label("Download & Update").is_some());
    h.state_mut().show_open_warnings(&json!({}));
    h.run_steps(2);
    assert!(h.query_by_label("Download & Update").is_some());

    // Click Download & Update -> ReadyToInstall.
    h.get_by_role_and_label(Role::Button, "Download & Update").click();
    h.run_steps(4);
    assert!(h.query_by_label("Install & Restart").is_some());

    // First click on Install & Restart triggers unsaved-changes guard (does NOT install yet) with 3 buttons.
    h.get_by_role_and_label(Role::Button, "Install & Restart").click();
    h.run_steps(3);
    assert!(installed.lock().unwrap().is_empty(), "must not install before unsaved-changes confirmation");
    assert!(h.query_by_label("Save & Update").is_some());
    assert!(h.query_by_label("Discard & Update").is_some());
    assert!(h.query_by_label("Cancel").is_some());

    // Clicking "Save & Update" on an untitled workbook without pick_save leaves it dirty and aborts install.
    h.get_by_role_and_label(Role::Button, "Save & Update").click();
    h.run_steps(3);
    assert!(installed.lock().unwrap().is_empty(), "must not install if saving dirty workbook did not succeed");
    assert!(h.query_by_label("Discard & Update").is_some());

    // Confirm Discard & Update -> invokes installer.
    h.get_by_role_and_label(Role::Button, "Discard & Update").click();
    h.run_steps(3);
    assert_eq!(installed.lock().unwrap().as_slice(), &["/tmp/mock.msi"]);

    // 3. Save & Update commits active edit and saves a path-backed dirty workbook, then installs cleanly.
    let saved_path = std::env::temp_dir().join(format!("duylong-updater-save-test-{}.xlsx", std::process::id()));
    let _ = std::fs::remove_file(&saved_path);
    let installed2 = Arc::new(Mutex::new(Vec::<String>::new()));
    let cap2 = installed2.clone();
    let svc2 = UpdaterService {
        current_version: "0.9.0".into(),
        check: Box::new(|_| mpsc::channel().1),
        download: Box::new(|_, _| mpsc::channel().1),
        install: Box::new(move |_info, path| {
            cap2.lock().unwrap().push(path.to_string());
            Ok(())
        }),
    };
    let mut session2 = Session::new();
    session2.new_workbook();
    session2.execute("file.save", json!({"path": saved_path.to_string_lossy()})).unwrap();
    session2.execute("cell.set", json!({"cell": "A1", "input": "99"})).unwrap();
    assert!(session2.active().unwrap().is_dirty());
    let mut h2 = harness(session2, Services { updater: Some(svc2), ..Default::default() });
    h2.state_mut().update_ui.status = UpdateStatus::ReadyToInstall { info: mock_info(), file_path: "/tmp/mock2.msi".into() };
    h2.run_steps(2);
    h2.get_by_role_and_label(Role::Button, "Install & Restart").click();
    h2.run_steps(3);
    assert!(installed2.lock().unwrap().is_empty());
    h2.get_by_role_and_label(Role::Button, "Save & Update").click();
    h2.run_steps(3);
    assert!(!h2.state().session.active().unwrap().is_dirty(), "workbook must be saved before installing");
    assert_eq!(installed2.lock().unwrap().as_slice(), &["/tmp/mock2.msi"]);
    let _ = std::fs::remove_file(&saved_path);

    // 4. Non-self-closing installer (MacosDmg) does NOT trigger the unsaved-changes guard.
    let installed3 = Arc::new(Mutex::new(Vec::<String>::new()));
    let cap3 = installed3.clone();
    let svc3 = UpdaterService {
        current_version: "0.9.0".into(),
        check: Box::new(|_| mpsc::channel().1),
        download: Box::new(|_, _| mpsc::channel().1),
        install: Box::new(move |_info, path| {
            cap3.lock().unwrap().push(path.to_string());
            Ok(())
        }),
    };
    let mut session3 = Session::new();
    session3.new_workbook();
    session3.execute("cell.set", json!({"cell": "A1", "input": "dirty"})).unwrap();
    let mut h3 = harness(session3, Services { updater: Some(svc3), ..Default::default() });
    let mut dmg_info = mock_info();
    dmg_info.install_kind = InstallKind::MacosDmg;
    h3.state_mut().update_ui.status = UpdateStatus::ReadyToInstall { info: dmg_info, file_path: "/tmp/mock.dmg".into() };
    h3.run_steps(2);
    h3.get_by_role_and_label(Role::Button, "Open Installer").click();
    h3.run_steps(3);
    assert_eq!(installed3.lock().unwrap().as_slice(), &["/tmp/mock.dmg"]);
}
