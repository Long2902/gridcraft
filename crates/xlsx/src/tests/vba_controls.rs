//! Tests for OLE2 `VBA` storage traversal, [MS-OVBA] decompression, fail-closed `.AutoFilter`
//! VBA event binding parsing, ActiveX/Form `TextBox` control extraction, passthrough warning
//! suppression, `codeName` round-tripping, and real-world `.xlsm` compatibility.

use gridcraft_core::CellRef;
use gridcraft_model::{SheetControlKind, VbaAutoFilterTarget, VbaEventTrigger, VbaFilterOp, VbaTextAtom};

use crate::cfb::Cfb;
use crate::testing::{build_vba_project, ovba_compress_literals, synthetic_search_xlsm, vba_compound_file};
use crate::{XlsxKind, read_xlsx, vba, write_xlsx_as};

#[test]
fn cfb_storage_streams_reads_vba_and_guards_against_sibling_cycles() {
    let mut raw = vba_compound_file(&[("dir", b"hello"), ("Sheet1", b"world")]);
    let cfb = Cfb::open(&raw).unwrap();
    let streams = cfb.storage_streams("VBA").unwrap();
    assert_eq!(streams.len(), 2);
    assert_eq!(streams[0], ("dir".to_string(), b"hello".to_vec()));
    assert_eq!(streams[1], ("Sheet1".to_string(), b"world".to_vec()));

    // Corrupt Sheet1's right_sibling to point back to entry 2 (cycle 2 <-> 3).
    let needle: Vec<u8> = "Sheet1".encode_utf16().flat_map(u16::to_le_bytes).collect();
    let entry_pos = raw.windows(needle.len()).position(|w| w == needle.as_slice()).unwrap();
    raw[entry_pos + 72..entry_pos + 76].copy_from_slice(&2u32.to_le_bytes());

    let cfb_cyclic = Cfb::open(&raw).unwrap();
    assert!(
        cfb_cyclic.storage_streams("VBA").is_err(),
        "visited-set loop guard must reject sibling cycles without hanging"
    );
}

#[test]
fn ovba_decompress_handles_literals_copy_tokens_and_hostile_inputs() {
    let sample = b"Private Sub TextBox2_Change()\r\nActiveSheet.ListObjects(\"bang\").Range.AutoFilter\r\nEnd Sub";
    let compressed = ovba_compress_literals(sample);
    let out = vba::ovba_decompress(&compressed).unwrap();
    assert_eq!(out, sample);

    // Hand-crafted copy token: write "ABCD" literally, then copy 4 bytes from offset 4 -> "ABCDABCD".
    // Chunk body = 1 (flag) + 4 (literals) + 2 (copy token) = 7 bytes -> chunk_size = 9 -> header = 0xB006.
    let copy_stream = [
        0x01, // sig
        0x06, 0xB0, // compressed chunk, size = 6 + 3 = 9 bytes total (7 body bytes)
        0b0001_0000, // token 4 is a copy token; tokens 0..3 are literals
        b'A', b'B', b'C', b'D',
        0x01, 0x30, // copy len=4 from offset=4
    ];
    assert_eq!(vba::ovba_decompress(&copy_stream).as_deref(), Some(b"ABCDABCD".as_slice()));

    // Hostile inputs return None without panicking.
    assert!(vba::ovba_decompress(&[]).is_none());
    assert!(vba::ovba_decompress(&[0x02, 0x00, 0xB0]).is_none(), "bad container signature");
    assert!(vba::ovba_decompress(&[0x01, 0x00, 0x80]).is_none(), "bad chunk signature (not 0b011)");
    assert!(vba::ovba_decompress(&[0x01, 0x02, 0xB0, 0x01, 0x00]).is_none(), "copy from empty output");
    // Raw chunk (`compressed == false`) with payload_len != 4096 must be rejected.
    let mut bad_raw = vec![0x01, 0x03, 0x30]; // sig=0b011, compressed=0, payload_len=4 (!= 4096)
    bad_raw.resize(4105, b'X');
    assert!(vba::ovba_decompress(&bad_raw).is_none(), "raw chunk with payload_len != 4096 must fail closed");
}

#[test]
fn synthetic_xlsm_parses_vba_controls_initial_filtered_row_and_roundtrips_cleanly() {
    let bytes = synthetic_search_xlsm(None, None);
    let (wb, report) = read_xlsx(&bytes).unwrap();

    assert_eq!(wb.code_name.as_deref(), Some("ThisWorkbook"));
    assert!(wb.vba_supported, "recognized TextBox2_Change + unused UDF must mark vba_supported = true");
    assert!(
        report.warnings.is_empty(),
        "supported VBA and supported TextBox controls must emit zero warnings, got: {:?}",
        report.warnings
    );

    assert_eq!(wb.vba_bindings.len(), 1);
    let b = &wb.vba_bindings[0];
    assert_eq!(
        b.trigger,
        VbaEventTrigger::ControlChange {
            sheet_code_name: "Sheet1".into(),
            control_name: "TextBox2".into(),
        }
    );
    assert_eq!(b.actions.len(), 1);
    let act = &b.actions[0];
    assert!(act.use_active_sheet);
    assert_eq!(act.target, VbaAutoFilterTarget::TableName("bang".into()));
    assert_eq!(act.field, Some(2));
    assert_eq!(act.op, VbaFilterOp::FilterValues);
    assert_eq!(
        act.criteria1,
        Some(vec![
            VbaTextAtom::Literal("*".into()),
            VbaTextAtom::Cell(CellRef::new(2, 1)),
            VbaTextAtom::Literal("*".into()),
        ])
    );

    let sh = wb.sheet(0).unwrap();
    assert_eq!(sh.code_name.as_deref(), Some("Sheet1"));
    assert_eq!(sh.controls.len(), 2);
    let tb1 = sh.controls.iter().find(|c| c.name == "TextBox1").unwrap();
    let tb2 = sh.controls.iter().find(|c| c.name == "TextBox2").unwrap();
    assert!(tb1.is_degenerate(), "4.5x8.25 stub TextBox1 must be flagged degenerate");
    assert!(!tb2.is_degenerate(), "main search TextBox2 must be non-degenerate");
    assert_eq!(tb2.kind, SheetControlKind::TextBox);
    assert_eq!(tb2.linked_cell.as_deref(), Some("B3"));

    // Row 8 (0-based 7) inside active table filter must be classified as filtered, not manual_hidden.
    let r7 = sh.rows.get(&7).unwrap();
    assert!(r7.hidden && r7.filtered && !r7.manual_hidden);
    assert!(sh.is_row_filtered(7));

    // Round-trip as .xlsm preserves vbaProject, controls passthrough, and codeNames without duplicate <sheetPr>.
    let saved = write_xlsx_as(&wb, XlsxKind::MacroWorkbook).unwrap();
    let mut pkg = crate::package::Package::open(&saved).unwrap();
    let sheet1_saved = String::from_utf8(pkg.read("xl/worksheets/sheet1.xml").unwrap().unwrap()).unwrap();
    assert_eq!(sheet1_saved.matches("<sheetPr").count(), 1, "must write exactly one <sheetPr>");
    assert!(sheet1_saved.contains("codeName=\"Sheet1\""));
    assert!(sheet1_saved.contains("<controls"), "passthrough <controls> must remain intact on save");

    let (wb2, report2) = read_xlsx(&saved).unwrap();
    assert!(wb2.vba_supported);
    assert!(report2.warnings.is_empty(), "reopened .xlsm warnings: {:?}", report2.warnings);
    assert_eq!(wb2.code_name.as_deref(), Some("ThisWorkbook"));
    assert_eq!(wb2.sheet(0).unwrap().code_name.as_deref(), Some("Sheet1"));
    assert_eq!(wb2.sheet(0).unwrap().controls.len(), 2);
}

#[test]
fn vba_fail_closed_when_procedural_udf_is_called_or_unsupported_sub_exists() {
    // 1. Calling ExtractNumber in G1 must fail-close vba_supported to false and emit macro warning.
    let called_udf = synthetic_search_xlsm(None, Some("=ExtractNumber(A8)"));
    let (wb_udf, rep_udf) = read_xlsx(&called_udf).unwrap();
    assert!(!wb_udf.vba_supported);
    assert!(wb_udf.vba_bindings.is_empty());
    assert!(rep_udf.warnings.iter().any(|w| w.contains("macros (VBA project) were kept but not executed")));

    // 2. Adding an unsupported Sub in Module2 must also fail-close vba_supported to false.
    let extra_sub = synthetic_search_xlsm(Some(("Module2", false, "Sub RunReport()\r\nMsgBox \"hi\"\r\nEnd Sub\r\n")), None);
    let (wb_sub, rep_sub) = read_xlsx(&extra_sub).unwrap();
    assert!(!wb_sub.vba_supported);
    assert!(rep_sub.warnings.iter().any(|w| w.contains("macros (VBA project) were kept but not executed")));

    // 3. A `<Control>_Change()` handler on Sheet3 for an unsupported/missing control (`ComboBox1_Change`)
    //    must fail-close `vba_supported = false` even if its body is a valid `.AutoFilter` call!
    let combo_vba = "Private Sub ComboBox1_Change()\r\nActiveSheet.ListObjects(\"bang\").Range.AutoFilter Field:=2, Criteria1:=\"*x*\"\r\nEnd Sub\r\n";
    let missing_ctrl = synthetic_search_xlsm(Some(("Sheet3", true, combo_vba)), None);
    let (wb_combo, rep_combo) = read_xlsx(&missing_ctrl).unwrap();
    assert!(!wb_combo.vba_supported, "ComboBox1_Change without a supported SheetControl must fail closed");
    assert!(rep_combo.warnings.iter().any(|w| w.contains("macros (VBA project) were kept but not executed")));

    // 4. UDF referenced inside Conditional Formatting or Data Validation also fails closed.
    let base = synthetic_search_xlsm(None, None);
    let (mut wb_cf, _) = read_xlsx(&base).unwrap();
    wb_cf.sheet_mut(0).unwrap().cond_formats.push(gridcraft_model::CondFormat {
        ranges: vec![gridcraft_core::RangeRef::parse("A8:A11").unwrap()],
        rule: gridcraft_model::CfRule::Expression {
            formula: "=ExtractNumber(A8)>0".into(),
            style: Box::default(),
        },
        priority: 1,
        stop_if_true: false,
    });
    let saved_cf = write_xlsx_as(&wb_cf, XlsxKind::MacroWorkbook).unwrap();
    let (wb_cf_reopened, rep_cf) = read_xlsx(&saved_cf).unwrap();
    assert!(!wb_cf_reopened.vba_supported, "UDF referenced in conditional formatting must keep vba_supported = false");
    assert!(rep_cf.warnings.iter().any(|w| w.contains("macros (VBA project) were kept but not executed")));

    // 5. A truncated `VBA/dir` stream missing `MODULEEND` (`0x002B`) before `PROJECTEND` (`0x0010`) fails closed.
    let mut trunc_dir = Vec::new();
    trunc_dir.extend_from_slice(&0x0019u16.to_le_bytes()); // MODULENAME without MODULEEND
    trunc_dir.extend_from_slice(&6u32.to_le_bytes());
    trunc_dir.extend_from_slice(b"Sheet1");
    trunc_dir.extend_from_slice(&0x0010u16.to_le_bytes()); // PROJECTEND while `cur` is still open
    trunc_dir.extend_from_slice(&0u32.to_le_bytes());
    let trunc_cfb = vba_compound_file(&[("dir", &ovba_compress_literals(&trunc_dir))]);
    assert!(vba::analyze_vba_project(&trunc_cfb, &wb_cf).is_none());
}

#[test]
fn worksheet_change_and_vml_form_edit_control_are_supported() {
    let ws_vba = concat!(
        "Private Sub Worksheet_Change(ByVal Target As Range)\r\n",
        "    If Not Intersect(Target, Range(\"B3\")) Is Nothing Then\r\n",
        "        Me.ListObjects(1).Range.AutoFilter Field:=2, Criteria1:=\"*\" & Range(\"B3\").Value & \"*\"\r\n",
        "    End If\r\n",
        "End Sub\r\n",
    );
    let vba_bin = build_vba_project(&[("Sheet1", true, ws_vba)]);
    let vml = r#"<xml xmlns:v="urn:schemas-microsoft-com:vml" xmlns:x="urn:schemas-microsoft-com:office:excel">
      <v:shape id="_x0000_s1025">
        <x:ClientData ObjectType="Edit">
          <x:Anchor>0, 4, 1, 2, 3, 10, 3, 4</x:Anchor>
          <x:FmlaLink>$B$3</x:FmlaLink>
        </x:ClientData>
      </v:shape>
    </xml>"#;
    let sheet_body = r#"<sheetPr codeName="Sheet1"/>
      <sheetData>
        <row r="3"><c r="B3" t="inlineStr"><is><t> galaxy </t></is></c></row>
        <row r="7"><c r="A7" t="inlineStr"><is><t>ID</t></is></c><c r="B7" t="inlineStr"><is><t>Name</t></is></c></row>
        <row r="8"><c r="A8" t="inlineStr"><is><t>1</t></is></c><c r="B8" t="inlineStr"><is><t>Galaxy S24</t></is></c></row>
      </sheetData>
      <legacyDrawing r:id="rId2"/>
      <tableParts count="1"><tablePart r:id="rId1"/></tableParts>"#;
    let sheet_rels = r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
      <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/table" Target="../tables/table1.xml"/>
      <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/vmlDrawing" Target="../drawings/vmlDrawing1.vml"/>
    </Relationships>"#;
    let table_xml = r#"<?xml version="1.0"?><table xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" id="1" name="T" displayName="T" ref="A7:B8"><autoFilter ref="A7:B8"/><tableColumns count="2"><tableColumn id="1" name="ID"/><tableColumn id="2" name="Name"/></tableColumns></table>"#;

    let zip = super::make_zip(&[
        ("[Content_Types].xml", super::CT.as_bytes()),
        ("_rels/.rels", super::ROOT_RELS.as_bytes()),
        (
            "xl/workbook.xml",
            br#"<?xml version="1.0"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Data" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
        ),
        (
            "xl/_rels/workbook.xml.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.microsoft.com/office/2006/relationships/vbaProject" Target="vbaProject.bin"/></Relationships>"#,
        ),
        ("xl/vbaProject.bin", &vba_bin),
        (
            "xl/worksheets/sheet1.xml",
            format!(r#"<?xml version="1.0"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">{sheet_body}</worksheet>"#).as_bytes(),
        ),
        ("xl/worksheets/_rels/sheet1.xml.rels", sheet_rels.as_bytes()),
        ("xl/drawings/vmlDrawing1.vml", vml.as_bytes()),
        ("xl/tables/table1.xml", table_xml.as_bytes()),
    ]);

    let (wb, report) = read_xlsx(&zip).unwrap();
    assert!(wb.vba_supported);
    assert!(
        !report.warnings.iter().any(|w| w.contains("macros") || w.contains("form controls") || w.contains("controls")),
        "warnings: {:?}",
        report.warnings
    );
    assert_eq!(wb.vba_bindings.len(), 1);
    assert_eq!(wb.vba_bindings[0].actions[0].target, VbaAutoFilterTarget::TableIndex(0));
    let sh = wb.sheet(0).unwrap();
    assert_eq!(sh.controls.len(), 1);
    assert_eq!(sh.controls[0].linked_cell.as_deref(), Some("B3"));
    assert_eq!(sh.controls[0].text, " galaxy ");
}

#[test]
fn real_bang_gia_16_11_xlsm_loads_cleanly_when_present() {
    let path = std::path::Path::new("/home/long/Downloads/BANG GIA 16.11.xlsm");
    if !path.exists() {
        return;
    }
    let bytes = std::fs::read(path).unwrap();
    let (wb, report) = read_xlsx(&bytes).unwrap();
    assert!(wb.vba_supported, "BANG GIA 16.11.xlsm must be recognized as vba_supported");
    assert!(
        !report.warnings.iter().any(|w| w.contains("macros") || w.contains("form controls")),
        "unexpected macro/control warnings on BANG GIA 16.11.xlsm: {:?}",
        report.warnings
    );
    assert_eq!(wb.code_name.as_deref(), Some("ThisWorkbook"));
    let sh = wb.sheet(0).unwrap();
    assert_eq!(sh.name, "ntin");
    assert_eq!(sh.code_name.as_deref(), Some("Sheet1"));
    assert_eq!(sh.controls.len(), 2);
    let tb1 = sh.controls.iter().find(|c| c.name == "TextBox1").unwrap();
    let tb2 = sh.controls.iter().find(|c| c.name == "TextBox2").unwrap();
    assert!(tb1.is_degenerate());
    assert!(!tb2.is_degenerate());
    assert_eq!(tb2.linked_cell.as_deref(), Some("B3"));
    assert!(sh.rows.get(&7).is_some_and(|r| r.hidden && r.filtered && !r.manual_hidden));
}
