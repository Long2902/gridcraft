//! Safe [MS-OVBA] decompression, `VBA/dir` module extraction, and fail-closed recognition of
//! worksheet/control `.AutoFilter` event macros.

use gridcraft_core::{CellRef, RangeRef, letters_to_col};
use gridcraft_formula::Expr;
use gridcraft_model::{
    CfRule, CfValueKind, ValidationKind, VbaAutoFilterAction, VbaAutoFilterTarget, VbaEventBinding, VbaEventTrigger, VbaFilterOp, VbaTextAtom,
    Workbook,
};

use crate::cfb::Cfb;

/// Upper bound on any decompressed OVBA stream (8 MiB).
pub(crate) const MAX_OVBA_OUT: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VbaAnalysis {
    pub bindings: Vec<VbaEventBinding>,
    pub fully_supported: bool,
}

fn u16_le(b: &[u8], at: usize) -> Option<u16> {
    let s = b.get(at..at.checked_add(2)?)?;
    Some(u16::from_le_bytes([*s.first()?, *s.get(1)?]))
}

fn u32_le(b: &[u8], at: usize) -> Option<u32> {
    let s = b.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes([*s.first()?, *s.get(1)?, *s.get(2)?, *s.get(3)?]))
}

/// Decompresses an [MS-OVBA] 2.4.1 `CompressedContainer`. Returns `None` on invalid headers,
/// out-of-range back-references, truncated tokens, or output exceeding [`MAX_OVBA_OUT`].
pub(crate) fn ovba_decompress(data: &[u8]) -> Option<Vec<u8>> {
    if *data.first()? != 0x01 {
        return None;
    }
    let mut out = Vec::new();
    let mut pos = 1usize;
    while pos < data.len() {
        let hdr = u16_le(data, pos)?;
        pos += 2;
        let sig = (hdr >> 12) & 0x07;
        if sig != 0b011 {
            return None;
        }
        let payload_len = usize::from(hdr & 0x0FFF) + 1;
        let compressed = ((hdr >> 15) & 1) == 1;
        if !compressed {
            // Raw chunk ([MS-OVBA] 2.4.1.3.1): CompressedChunkSize MUST be 4098 -> 4096 raw bytes.
            if payload_len != 4096 {
                return None;
            }
            let slice = data.get(pos..pos.checked_add(4096)?)?;
            if out.len().checked_add(slice.len())? > MAX_OVBA_OUT {
                return None;
            }
            out.extend_from_slice(slice);
            pos += 4096;
            continue;
        }
        let chunk_end = pos.checked_add(payload_len)?;
        if chunk_end > data.len() {
            return None;
        }
        let chunk_start_out = out.len();
        while pos < chunk_end {
            let flags = *data.get(pos)?;
            pos += 1;
            for bit in 0..8u8 {
                if pos >= chunk_end {
                    break;
                }
                if ((flags >> bit) & 1) == 0 {
                    if out.len() >= MAX_OVBA_OUT || out.len().checked_sub(chunk_start_out)? >= 4096 {
                        return None;
                    }
                    out.push(*data.get(pos)?);
                    pos += 1;
                } else {
                    if pos.checked_add(2)? > chunk_end {
                        return None;
                    }
                    let tok = u16_le(data, pos)?;
                    pos += 2;
                    let decompressed_len = out.len().checked_sub(chunk_start_out)?;
                    if decompressed_len == 0 || decompressed_len >= 4096 {
                        return None;
                    }
                    let bit_count = (usize::BITS - (decompressed_len - 1).leading_zeros()).max(4);
                    if bit_count > 12 {
                        return None;
                    }
                    let shift = 16u32.checked_sub(bit_count)?;
                    let length_mask = 0xFFFFu16 >> bit_count;
                    let offset_mask = !length_mask;
                    let length = usize::from(tok & length_mask) + 3;
                    let offset = usize::from((tok & offset_mask) >> shift) + 1;
                    if offset > decompressed_len
                        || decompressed_len.checked_add(length)? > 4096
                        || out.len().checked_add(length)? > MAX_OVBA_OUT
                    {
                        return None;
                    }
                    for _ in 0..length {
                        let src = out.len().checked_sub(offset)?;
                        let b = *out.get(src)?;
                        out.push(b);
                    }
                }
            }
        }
    }
    Some(out)
}

#[derive(Default, Debug)]
struct RawModule {
    name: String,
    stream_name: String,
    text_offset: Option<usize>,
    is_document: bool,
    is_procedural: bool,
}

fn decode_utf16le(bytes: &[u8]) -> Option<String> {
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let units: Vec<u16> = (0..bytes.len() / 2).filter_map(|i| u16_le(bytes, i * 2)).collect();
    Some(String::from_utf16_lossy(&units))
}

fn decode_cp1252(bytes: &[u8]) -> String {
    const CP1252_80_9F: [char; 32] = [
        '\u{20AC}', '\u{FFFD}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}', '\u{02C6}', '\u{2030}', '\u{0160}',
        '\u{2039}', '\u{0152}', '\u{FFFD}', '\u{017D}', '\u{FFFD}', '\u{FFFD}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}',
        '\u{2013}', '\u{2014}', '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{FFFD}', '\u{017E}', '\u{0178}',
    ];
    let mut s = String::with_capacity(bytes.len());
    for &b in bytes {
        if b < 0x80 {
            s.push(char::from(b));
        } else if b < 0xA0 {
            s.push(CP1252_80_9F.get(usize::from(b - 0x80)).copied().unwrap_or('\u{FFFD}'));
        } else {
            s.push(char::from(b));
        }
    }
    s
}

fn decode_vba_text(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_owned(),
        Err(_) => decode_cp1252(bytes),
    }
}

/// Parses `VBA/dir` TLV records ([MS-OVBA] 2.3.4.2).
fn parse_vba_dir(dir: &[u8]) -> Option<Vec<RawModule>> {
    let mut modules = Vec::new();
    let mut cur: Option<RawModule> = None;
    let mut pos = 0usize;
    let mut saw_end = false;
    while pos.checked_add(6)? <= dir.len() {
        let id = u16_le(dir, pos)?;
        let sz = u32_le(dir, pos + 2)? as usize;
        // PROJECTVERSION (0x0009) has Reserved=4 in the size slot followed by 4B major + 2B minor = 6B.
        let actual = if id == 0x0009 { 6usize } else { sz };
        let payload_end = pos.checked_add(6)?.checked_add(actual)?;
        let payload = dir.get(pos + 6..payload_end)?;
        pos = payload_end;
        match id {
            0x0010 => {
                saw_end = true;
                break;
            }
            0x0019 => {
                if cur.is_some() {
                    return None;
                }
                cur = Some(RawModule { name: decode_vba_text(payload), ..RawModule::default() });
            }
            0x0047 => {
                if let (Some(m), Some(u)) = (cur.as_mut(), decode_utf16le(payload))
                    && !u.is_empty()
                {
                    m.name = u;
                }
            }
            0x001A => {
                if let Some(m) = cur.as_mut() {
                    m.stream_name = decode_vba_text(payload);
                }
            }
            0x0032 => {
                if let (Some(m), Some(u)) = (cur.as_mut(), decode_utf16le(payload))
                    && !u.is_empty()
                {
                    m.stream_name = u;
                }
            }
            0x0031 => {
                if let (Some(m), Some(off)) = (cur.as_mut(), u32_le(payload, 0)) {
                    m.text_offset = Some(off as usize);
                }
            }
            0x0021 => {
                if let Some(m) = cur.as_mut() {
                    m.is_procedural = true;
                }
            }
            0x0022 => {
                if let Some(m) = cur.as_mut() {
                    m.is_document = true;
                }
            }
            0x002B => {
                if let Some(m) = cur.take() {
                    modules.push(m);
                }
            }
            _ => {}
        }
    }
    if !saw_end || cur.is_some() {
        return None;
    }
    Some(modules)
}

/// Parses `xl/vbaProject.bin` and analyzes all VBA modules against `wb`.
/// Returns `None` when `bytes` is not a valid OVBA project (so fake `vbaProject` blobs in tests
/// remain `vba_supported = false` and still trigger the preserved-macros warning).
pub(crate) fn analyze_vba_project(bytes: &[u8], wb: &Workbook) -> Option<VbaAnalysis> {
    let cfb = Cfb::open(bytes).ok()?;
    let streams = cfb.storage_streams("VBA").ok()?;
    let (_, dir_compressed) = streams.iter().find(|(n, _)| n.eq_ignore_ascii_case("dir"))?;
    let dir = ovba_decompress(dir_compressed)?;
    let modules = parse_vba_dir(&dir)?;
    if modules.is_empty() {
        return None;
    }

    let mut bindings = Vec::new();
    let mut udf_names = Vec::new();
    let mut has_unsupported = false;

    for m in &modules {
        let Some(offset) = m.text_offset else {
            has_unsupported = true;
            continue;
        };
        let stream_key = if m.stream_name.is_empty() { m.name.as_str() } else { m.stream_name.as_str() };
        let Some((_, stream)) = streams
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(stream_key))
            .or_else(|| streams.iter().find(|(n, _)| n.eq_ignore_ascii_case(&m.name)))
        else {
            has_unsupported = true;
            continue;
        };
        let Some(compressed) = stream.get(offset..) else {
            has_unsupported = true;
            continue;
        };
        let Some(src_bytes) = ovba_decompress(compressed) else {
            has_unsupported = true;
            continue;
        };
        let src = decode_vba_text(&src_bytes);
        analyze_module_source(&src, &m.name, m.is_document, m.is_procedural, wb, &mut bindings, &mut udf_names, &mut has_unsupported);
    }

    let udf_used = udf_called_in_workbook(wb, &udf_names);
    let fully_supported = !bindings.is_empty() && !has_unsupported && !udf_used;
    Some(VbaAnalysis { bindings: if fully_supported { bindings } else { Vec::new() }, fully_supported })
}

fn strip_vba_comment(line: &str) -> &str {
    let trimmed = line.trim_start();
    if starts_with_ci(trimmed, "Rem ") || trimmed.eq_ignore_ascii_case("Rem") {
        return "";
    }
    let mut in_quotes = false;
    let mut chars = line.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if ch == '"' {
            if in_quotes && chars.peek().is_some_and(|(_, next)| *next == '"') {
                let _ = chars.next();
            } else {
                in_quotes = !in_quotes;
            }
        } else if ch == '\'' && !in_quotes {
            return line.get(..idx).unwrap_or("");
        }
    }
    line
}

fn normalize_vba_statements(src: &str) -> Vec<String> {
    let normalized = src.replace("\r\n", "\n").replace('\r', "\n");
    let mut logical_lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for raw in normalized.split('\n') {
        let no_comment = strip_vba_comment(raw).trim_end_matches([' ', '\t']);
        let continuation = no_comment.strip_suffix(" _").or_else(|| no_comment.strip_suffix("\t_")).or_else(|| (no_comment == "_").then_some(""));
        if let Some(stem) = continuation {
            if !current.is_empty() && !stem.is_empty() {
                current.push(' ');
            }
            current.push_str(stem.trim_start());
            continue;
        }
        if !current.is_empty() {
            if !no_comment.trim().is_empty() {
                current.push(' ');
                current.push_str(no_comment.trim());
            }
            logical_lines.push(std::mem::take(&mut current));
        } else {
            logical_lines.push(no_comment.trim().to_string());
        }
    }
    if !current.is_empty() {
        logical_lines.push(current);
    }

    let mut stmts = Vec::new();
    for line in logical_lines {
        let t = line.trim();
        if t.is_empty() || starts_with_ci(t, "Attribute ") {
            continue;
        }
        for part in split_colon_statements(t) {
            let p = part.trim();
            if !p.is_empty() && !starts_with_ci(p, "Attribute ") {
                stmts.push(p.to_string());
            }
        }
    }
    stmts
}

fn split_colon_statements(line: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes.get(i).copied().unwrap_or(0);
        if b == b'"' {
            if in_quotes && bytes.get(i + 1) == Some(&b'"') {
                i += 2;
                continue;
            }
            in_quotes = !in_quotes;
        } else if !in_quotes {
            match b {
                b'(' => paren += 1,
                b')' => paren = (paren - 1).max(0),
                b'[' => bracket += 1,
                b']' => bracket = (bracket - 1).max(0),
                b':' if paren == 0 && bracket == 0 && bytes.get(i + 1) != Some(&b'=') => {
                    if let Some(seg) = line.get(start..i) {
                        out.push(seg);
                    }
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    if let Some(seg) = line.get(start..) {
        out.push(seg);
    }
    out
}

fn starts_with_ci(s: &str, prefix: &str) -> bool {
    s.get(..prefix.len()).is_some_and(|p| p.eq_ignore_ascii_case(prefix))
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    s.get(..prefix.len()).filter(|p| p.eq_ignore_ascii_case(prefix)).and_then(|_| s.get(prefix.len()..))
}

fn strip_suffix_ci<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let start = s.len().checked_sub(suffix.len())?;
    s.get(start..).filter(|p| p.eq_ignore_ascii_case(suffix)).and_then(|_| s.get(..start))
}

enum OpenProc {
    Sub { name: String, params: String, stmts: Vec<String> },
    Function { name: String, stmts: Vec<String> },
    Property { stmts: Vec<String> },
}

fn strip_proc_modifiers(mut s: &str) -> &str {
    loop {
        let next = strip_prefix_ci(s, "Private ")
            .or_else(|| strip_prefix_ci(s, "Public "))
            .or_else(|| strip_prefix_ci(s, "Friend "))
            .or_else(|| strip_prefix_ci(s, "Static "));
        match next {
            Some(rest) => s = rest.trim_start(),
            None => return s,
        }
    }
}

fn parse_proc_header(rest: &str) -> Option<(&str, &str)> {
    let rest = rest.trim();
    match rest.find('(') {
        Some(open) => {
            let name = rest.get(..open)?.trim();
            let after = rest.get(open + 1..)?;
            let close = after.rfind(')')?;
            let params = after.get(..close)?.trim();
            (!name.is_empty()).then_some((name, params))
        }
        None => {
            let name = rest.split_whitespace().next()?.trim();
            (!name.is_empty()).then_some((name, ""))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn analyze_module_source(
    src: &str,
    module_name: &str,
    is_document: bool,
    is_procedural: bool,
    wb: &Workbook,
    bindings: &mut Vec<VbaEventBinding>,
    udf_names: &mut Vec<String>,
    has_unsupported: &mut bool,
) {
    let stmts = normalize_vba_statements(src);
    let mut proc_state: Option<OpenProc> = None;

    for stmt in stmts {
        if let Some(cur) = proc_state.as_mut() {
            let done = match cur {
                OpenProc::Sub { .. } => stmt.eq_ignore_ascii_case("End Sub"),
                OpenProc::Function { .. } => stmt.eq_ignore_ascii_case("End Function"),
                OpenProc::Property { .. } => stmt.eq_ignore_ascii_case("End Property"),
            };
            if done {
                if let Some(finished) = proc_state.take() {
                    finish_proc(finished, module_name, is_document, is_procedural, wb, bindings, udf_names, has_unsupported);
                }
            } else {
                match cur {
                    OpenProc::Sub { stmts, .. } | OpenProc::Function { stmts, .. } | OpenProc::Property { stmts } => stmts.push(stmt),
                }
            }
            continue;
        }

        // Module-level declarations.
        if is_benign_module_option(&stmt) {
            continue;
        }
        let bare = strip_proc_modifiers(&stmt);
        if let Some(rest) = strip_prefix_ci(bare, "Sub ") {
            if let Some((name, params)) = parse_proc_header(rest) {
                proc_state = Some(OpenProc::Sub { name: name.to_string(), params: params.to_string(), stmts: Vec::new() });
            } else {
                *has_unsupported = true;
            }
        } else if let Some(rest) = strip_prefix_ci(bare, "Function ") {
            if let Some((name, _)) = parse_proc_header(rest) {
                proc_state = Some(OpenProc::Function { name: name.to_string(), stmts: Vec::new() });
            } else {
                *has_unsupported = true;
            }
        } else if strip_prefix_ci(bare, "Property Get ")
            .or_else(|| strip_prefix_ci(bare, "Property Let "))
            .or_else(|| strip_prefix_ci(bare, "Property Set "))
            .is_some()
        {
            proc_state = Some(OpenProc::Property { stmts: Vec::new() });
        } else {
            *has_unsupported = true;
        }
    }

    if proc_state.is_some() {
        *has_unsupported = true;
    }
}

fn is_benign_module_option(stmt: &str) -> bool {
    stmt.eq_ignore_ascii_case("Option Explicit")
        || stmt.eq_ignore_ascii_case("Option Compare Text")
        || stmt.eq_ignore_ascii_case("Option Compare Binary")
        || stmt.eq_ignore_ascii_case("Option Base 0")
        || stmt.eq_ignore_ascii_case("Option Base 1")
}

#[allow(clippy::too_many_arguments)]
fn finish_proc(
    proc_item: OpenProc,
    module_name: &str,
    is_document: bool,
    is_procedural: bool,
    wb: &Workbook,
    bindings: &mut Vec<VbaEventBinding>,
    udf_names: &mut Vec<String>,
    has_unsupported: &mut bool,
) {
    match proc_item {
        OpenProc::Property { stmts } => {
            if !stmts.is_empty() {
                *has_unsupported = true;
            }
        }
        OpenProc::Function { name, stmts } => {
            if is_procedural {
                udf_names.push(name);
            } else if !stmts.is_empty() {
                *has_unsupported = true;
            }
        }
        OpenProc::Sub { name, params, stmts } => {
            if stmts.is_empty() {
                return;
            }
            let Some(sheet_idx) = wb.sheet_by_code_name(module_name) else {
                *has_unsupported = true;
                return;
            };
            if !is_document {
                *has_unsupported = true;
                return;
            }
            if name.eq_ignore_ascii_case("Worksheet_Change") {
                match parse_worksheet_change_body(&stmts) {
                    Some((target_range, actions)) if !actions.is_empty() => {
                        bindings.push(VbaEventBinding {
                            trigger: VbaEventTrigger::WorksheetChange { sheet_code_name: module_name.to_string(), target_range },
                            actions,
                        });
                    }
                    _ => *has_unsupported = true,
                }
            } else if let Some(ctrl_name) = strip_suffix_ci(&name, "_Change") {
                let has_matching_control = wb
                    .sheet(sheet_idx)
                    .is_some_and(|sh| sh.controls.iter().any(|c| c.name.eq_ignore_ascii_case(ctrl_name)));
                if ctrl_name.is_empty()
                    || !is_valid_vba_ident(ctrl_name)
                    || !params.trim().is_empty()
                    || !has_matching_control
                {
                    *has_unsupported = true;
                    return;
                }
                let actions: Option<Vec<VbaAutoFilterAction>> = stmts.iter().map(|s| parse_autofilter_stmt(s, false)).collect();
                match actions {
                    Some(actions) if !actions.is_empty() => {
                        bindings.push(VbaEventBinding {
                            trigger: VbaEventTrigger::ControlChange {
                                sheet_code_name: module_name.to_string(),
                                control_name: ctrl_name.to_string(),
                            },
                            actions,
                        });
                    }
                    _ => *has_unsupported = true,
                }
            } else {
                *has_unsupported = true;
            }
        }
    }
}

fn parse_worksheet_change_body(stmts: &[String]) -> Option<(Option<RangeRef>, Vec<VbaAutoFilterAction>)> {
    // Support optional `If Not Intersect(Target, Range("B3")) Is Nothing Then ... End If`
    // or single-line `If Not Intersect(Target, Range("B3")) Is Nothing Then <stmt>`.
    if stmts.len() == 1 {
        let only = stmts.first()?;
        if let Some((r, inner)) = parse_single_line_intersect_if(only) {
            let act = parse_autofilter_stmt(inner, true)?;
            return Some((Some(r), vec![act]));
        }
    }
    if stmts.len() >= 3
        && let (Some(first), Some(last)) = (stmts.first(), stmts.last())
        && last.eq_ignore_ascii_case("End If")
        && let Some(r) = parse_block_intersect_if(first)
    {
        let inner = stmts.get(1..stmts.len() - 1)?;
        let actions: Option<Vec<VbaAutoFilterAction>> = inner.iter().map(|s| parse_autofilter_stmt(s, true)).collect();
        return Some((Some(r), actions?));
    }
    let actions: Option<Vec<VbaAutoFilterAction>> = stmts.iter().map(|s| parse_autofilter_stmt(s, true)).collect();
    Some((None, actions?))
}

fn parse_block_intersect_if(stmt: &str) -> Option<RangeRef> {
    let rest = strip_prefix_ci(stmt.trim(), "If ")?;
    let body = strip_suffix_ci(rest.trim(), " Then")?;
    parse_not_intersect_cond(body.trim())
}

fn parse_single_line_intersect_if(stmt: &str) -> Option<(RangeRef, &str)> {
    let rest = strip_prefix_ci(stmt.trim(), "If ")?;
    let idx = find_ci_outside_quotes(rest, " Then ")?;
    let cond = rest.get(..idx)?.trim();
    let inner = rest.get(idx + " Then ".len()..)?.trim();
    if inner.is_empty() {
        return None;
    }
    Some((parse_not_intersect_cond(cond)?, inner))
}

fn parse_not_intersect_cond(cond: &str) -> Option<RangeRef> {
    let rest = strip_prefix_ci(cond.trim(), "Not ")?;
    let body = strip_suffix_ci(rest.trim(), " Is Nothing")?;
    let args_str = strip_prefix_ci(body.trim(), "Intersect(").or_else(|| strip_prefix_ci(body.trim(), "Application.Intersect("))?;
    let args_str = args_str.strip_suffix(')')?;
    let parts = split_top_level_commas(args_str);
    if parts.len() != 2 {
        return None;
    }
    let p0 = parts.first()?.trim();
    let p1 = parts.get(1)?.trim();
    let range_arg = if p0.eq_ignore_ascii_case("Target") {
        p1
    } else if p1.eq_ignore_ascii_case("Target") {
        p0
    } else {
        return None;
    };
    parse_vba_range_expr(range_arg)
}

fn parse_vba_range_expr(expr: &str) -> Option<RangeRef> {
    let s = strip_sheet_qualifier_me_or_active(expr.trim()).0;
    if let Some(bracket) = s.strip_prefix('[').and_then(|x| x.strip_suffix(']')) {
        return RangeRef::parse(&bracket.replace('$', ""));
    }
    let inside = strip_prefix_ci(s, "Range(")?.strip_suffix(')')?.trim();
    let lit = unquote_vba_string(inside)?;
    RangeRef::parse(&lit.replace('$', ""))
}

fn strip_sheet_qualifier_me_or_active(s: &str) -> (&str, bool) {
    if let Some(rest) = strip_prefix_ci(s, "ActiveSheet.") {
        (rest, true)
    } else if let Some(rest) = strip_prefix_ci(s, "Me.") {
        (rest, false)
    } else {
        (s, false)
    }
}

fn find_ci_outside_quotes(hay: &str, needle: &str) -> Option<usize> {
    let mut in_quotes = false;
    let bytes = hay.as_bytes();
    let nlen = needle.len();
    let mut i = 0usize;
    while i + nlen <= bytes.len() {
        let b = bytes.get(i).copied().unwrap_or(0);
        if b == b'"' {
            if in_quotes && bytes.get(i + 1) == Some(&b'"') {
                i += 2;
                continue;
            }
            in_quotes = !in_quotes;
        } else if !in_quotes && hay.get(i..i + nlen).is_some_and(|s| s.eq_ignore_ascii_case(needle)) {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn parse_autofilter_stmt(stmt: &str, allow_target: bool) -> Option<VbaAutoFilterAction> {
    let s = stmt.trim();
    let idx = find_ci_outside_quotes(s, ".AutoFilter")?;
    let receiver = s.get(..idx)?.trim();
    let after = s.get(idx + ".AutoFilter".len()..)?;
    if let Some(first) = after.chars().next()
        && !first.is_whitespace()
        && first != '('
    {
        return None;
    }
    let (target, use_active_sheet) = parse_autofilter_target(receiver)?;
    let mut args_raw = after.trim();
    if let Some(inner) = args_raw.strip_prefix('(').and_then(|x| x.strip_suffix(')')) {
        args_raw = inner.trim();
    }
    if args_raw.is_empty() {
        return Some(VbaAutoFilterAction {
            use_active_sheet,
            target,
            field: None,
            criteria1: None,
            criteria2: None,
            op: VbaFilterOp::And,
        });
    }

    let mut field: Option<u32> = None;
    let mut criteria1: Option<Vec<VbaTextAtom>> = None;
    let mut criteria2: Option<Vec<VbaTextAtom>> = None;
    let mut op = VbaFilterOp::And;

    for (pos_idx, raw_arg) in split_top_level_commas(args_raw).into_iter().enumerate() {
        let arg = raw_arg.trim();
        if arg.is_empty() {
            continue;
        }
        if let Some((name, val)) = split_named_arg(arg) {
            let n = name.trim();
            let v = val.trim();
            if n.eq_ignore_ascii_case("Field") {
                let f = v.parse::<u32>().ok().filter(|&f| f >= 1)?;
                field = Some(f);
            } else if n.eq_ignore_ascii_case("Criteria1") {
                criteria1 = Some(parse_vba_text_expr(v, allow_target)?);
            } else if n.eq_ignore_ascii_case("Criteria2") {
                criteria2 = Some(parse_vba_text_expr(v, allow_target)?);
            } else if n.eq_ignore_ascii_case("Operator") {
                op = parse_vba_filter_op(v)?;
            } else if n.eq_ignore_ascii_case("VisibleDropDown") {
                if !(v.eq_ignore_ascii_case("True") || v == "1" || v == "-1") {
                    return None;
                }
            } else {
                return None;
            }
        } else {
            match pos_idx {
                0 => {
                    let f = arg.parse::<u32>().ok().filter(|&f| f >= 1)?;
                    field = Some(f);
                }
                1 => criteria1 = Some(parse_vba_text_expr(arg, allow_target)?),
                2 => op = parse_vba_filter_op(arg)?,
                3 => criteria2 = Some(parse_vba_text_expr(arg, allow_target)?),
                _ => return None,
            }
        }
    }

    if field.is_none() && (criteria1.is_some() || criteria2.is_some()) {
        return None;
    }

    Some(VbaAutoFilterAction { use_active_sheet, target, field, criteria1, criteria2, op })
}

fn parse_autofilter_target(receiver: &str) -> Option<(VbaAutoFilterTarget, bool)> {
    let (rest, use_active) = strip_sheet_qualifier_me_or_active(receiver.trim());
    if let Some(lo_body) = strip_prefix_ci(rest, "ListObjects(") {
        let lo_rest = strip_suffix_ci(lo_body, ").Range").or_else(|| lo_body.strip_suffix(')'))?;
        let arg = lo_rest.trim();
        if let Some(name) = unquote_vba_string(arg) {
            return (!name.is_empty()).then_some((VbaAutoFilterTarget::TableName(name), use_active));
        }
        let idx_1based = arg.parse::<usize>().ok().filter(|&i| i >= 1)?;
        return Some((VbaAutoFilterTarget::TableIndex(idx_1based - 1), use_active));
    }
    if rest.eq_ignore_ascii_case("AutoFilter.Range") || rest.eq_ignore_ascii_case("Cells") {
        return Some((VbaAutoFilterTarget::SheetAutoFilter, use_active));
    }
    if let Some(r) = parse_vba_range_expr(rest) {
        return Some((VbaAutoFilterTarget::Range(r), use_active));
    }
    None
}

fn parse_vba_filter_op(v: &str) -> Option<VbaFilterOp> {
    if v.eq_ignore_ascii_case("xlAnd") || v == "1" {
        Some(VbaFilterOp::And)
    } else if v.eq_ignore_ascii_case("xlOr") || v == "2" {
        Some(VbaFilterOp::Or)
    } else if v.eq_ignore_ascii_case("xlFilterValues") || v == "7" {
        Some(VbaFilterOp::FilterValues)
    } else {
        None
    }
}

fn split_named_arg(arg: &str) -> Option<(&str, &str)> {
    let mut in_quotes = false;
    let mut paren = 0i32;
    let bytes = arg.as_bytes();
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        let b = bytes.get(i).copied().unwrap_or(0);
        if b == b'"' {
            if in_quotes && bytes.get(i + 1) == Some(&b'"') {
                i += 2;
                continue;
            }
            in_quotes = !in_quotes;
        } else if !in_quotes {
            match b {
                b'(' => paren += 1,
                b')' => paren = (paren - 1).max(0),
                b':' if paren == 0 && bytes.get(i + 1) == Some(&b'=') => {
                    return Some((arg.get(..i)?, arg.get(i + 2..)?));
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

fn split_top_level_commas(s: &str) -> Vec<&str> {
    split_top_level_delim(s, b',')
}

fn split_top_level_delim(s: &str, delim: u8) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes.get(i).copied().unwrap_or(0);
        if b == b'"' {
            if in_quotes && bytes.get(i + 1) == Some(&b'"') {
                i += 2;
                continue;
            }
            in_quotes = !in_quotes;
        } else if !in_quotes {
            match b {
                b'(' => paren += 1,
                b')' => paren = (paren - 1).max(0),
                b'[' => bracket += 1,
                b']' => bracket = (bracket - 1).max(0),
                x if x == delim && paren == 0 && bracket == 0 => {
                    if let Some(seg) = s.get(start..i) {
                        out.push(seg);
                    }
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    if let Some(seg) = s.get(start..) {
        out.push(seg);
    }
    out
}

fn unquote_vba_string(s: &str) -> Option<String> {
    let t = s.trim();
    if t.len() < 2 || !t.starts_with('"') || !t.ends_with('"') {
        return None;
    }
    let inner = t.get(1..t.len() - 1)?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '"' {
            if chars.peek() == Some(&'"') {
                let _ = chars.next();
                out.push('"');
            } else {
                return None;
            }
        } else {
            out.push(c);
        }
    }
    Some(out)
}

fn parse_vba_text_expr(expr: &str, allow_target: bool) -> Option<Vec<VbaTextAtom>> {
    let parts = split_top_level_delim(expr.trim(), b'&');
    if parts.is_empty() {
        return None;
    }
    let mut atoms = Vec::with_capacity(parts.len());
    for part in parts {
        atoms.push(parse_vba_text_atom(part.trim(), allow_target)?);
    }
    Some(atoms)
}

fn strip_outer_parens(mut s: &str) -> &str {
    loop {
        let t = s.trim();
        if let Some(inner) = strip_prefix_ci(t, "CStr(").and_then(|x| x.strip_suffix(')')) {
            s = inner;
            continue;
        }
        if t.starts_with('(')
            && t.ends_with(')')
            && balanced_outer_parens(t)
            && let Some(inner) = t.get(1..t.len() - 1)
        {
            s = inner;
            continue;
        }
        return t;
    }
}

fn balanced_outer_parens(s: &str) -> bool {
    let mut depth = 0i32;
    let mut in_quotes = false;
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes.get(i).copied().unwrap_or(0);
        if b == b'"' {
            if in_quotes && bytes.get(i + 1) == Some(&b'"') {
                i += 2;
                continue;
            }
            in_quotes = !in_quotes;
        } else if !in_quotes {
            if b == b'(' {
                depth += 1;
            } else if b == b')' {
                depth -= 1;
                if depth == 0 && i + 1 < bytes.len() {
                    return false;
                }
            }
        }
        i += 1;
    }
    depth == 0
}

fn strip_value_or_text_prop(s: &str) -> &str {
    strip_suffix_ci(s, ".Value")
        .or_else(|| strip_suffix_ci(s, ".Text"))
        .or_else(|| strip_suffix_ci(s, ".Value2"))
        .unwrap_or(s)
}

fn parse_vba_text_atom(raw: &str, allow_target: bool) -> Option<VbaTextAtom> {
    let s = strip_outer_parens(raw);
    if let Some(lit) = unquote_vba_string(s) {
        return Some(VbaTextAtom::Literal(lit));
    }
    if let Ok(num) = s.parse::<i64>() {
        return Some(VbaTextAtom::Literal(num.to_string()));
    }
    let no_prop = strip_value_or_text_prop(s).trim();
    let (core, _) = strip_sheet_qualifier_me_or_active(no_prop);
    // `[b3]` or `[$B$3]`
    if let Some(bracket) = core.strip_prefix('[').and_then(|x| x.strip_suffix(']')) {
        let cell = CellRef::parse(&bracket.trim().replace('$', ""))?;
        return Some(VbaTextAtom::Cell(cell));
    }
    // `Range("B3")`
    if let Some(inside) = strip_prefix_ci(core, "Range(").and_then(|x| x.strip_suffix(')')) {
        let addr = unquote_vba_string(inside.trim())?;
        let cell = CellRef::parse(&addr.trim().replace('$', ""))?;
        return Some(VbaTextAtom::Cell(cell));
    }
    // `Cells(r, c)`
    if let Some(inside) = strip_prefix_ci(core, "Cells(").and_then(|x| x.strip_suffix(')')) {
        let args = split_top_level_commas(inside);
        if args.len() != 2 {
            return None;
        }
        let row_1 = args.first()?.trim().parse::<u32>().ok().filter(|&r| r >= 1)?;
        let col_arg = args.get(1)?.trim();
        let col_0 = if let Some(col_str) = unquote_vba_string(col_arg) {
            letters_to_col(col_str.trim())?
        } else {
            col_arg.parse::<u32>().ok().filter(|&c| c >= 1)? - 1
        };
        let cell = CellRef::new(row_1 - 1, col_0);
        if !cell.is_valid() {
            return None;
        }
        return Some(VbaTextAtom::Cell(cell));
    }
    if allow_target && core.eq_ignore_ascii_case("Target") {
        return Some(VbaTextAtom::TargetText);
    }
    if is_valid_vba_ident(core) {
        return Some(VbaTextAtom::ControlText(core.to_string()));
    }
    None
}

fn is_valid_vba_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else { return false };
    if !(first.is_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_alphanumeric() || c == '_')
}

fn normalize_callee_name(name: &str) -> &str {
    strip_prefix_ci(name, "_xlfn.")
        .or_else(|| strip_prefix_ci(name, "_xludf."))
        .unwrap_or(name)
}

fn expr_calls_udf(expr: &Expr, udfs: &[String]) -> bool {
    let mut hit = false;
    expr.walk(&mut |e| {
        if hit {
            return;
        }
        match e {
            Expr::Call(n, _) | Expr::Name(n) => {
                let clean = normalize_callee_name(n);
                let bare = clean.rsplit_once('!').map_or(clean, |(_, b)| b);
                if udfs.iter().any(|u| u.eq_ignore_ascii_case(bare)) {
                    hit = true;
                }
            }
            _ => {}
        }
    });
    hit
}

fn raw_text_mentions_ident(text: &str, udfs: &[String]) -> bool {
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() || ch == '_' || ch == '.' {
            cur.push(ch);
        } else if !cur.is_empty() {
            let clean = normalize_callee_name(&cur);
            if udfs.iter().any(|u| u.eq_ignore_ascii_case(clean)) {
                return true;
            }
            cur.clear();
        }
    }
    if !cur.is_empty() {
        let clean = normalize_callee_name(&cur);
        if udfs.iter().any(|u| u.eq_ignore_ascii_case(clean)) {
            return true;
        }
    }
    false
}

fn formula_text_calls_udf(formula: &str, udfs: &[String]) -> bool {
    let body = formula.strip_prefix('=').unwrap_or(formula);
    match gridcraft_formula::parse(body) {
        Ok(expr) => expr_calls_udf(&expr, udfs),
        Err(_) => raw_text_mentions_ident(body, udfs),
    }
}

fn cf_value_calls_udf(vk: &CfValueKind, udfs: &[String]) -> bool {
    match vk {
        CfValueKind::Formula(f) => formula_text_calls_udf(f, udfs),
        _ => false,
    }
}

fn cf_rule_calls_udf(rule: &CfRule, udfs: &[String]) -> bool {
    match rule {
        CfRule::CellIs { a, b, .. } => {
            formula_text_calls_udf(a, udfs) || b.as_deref().is_some_and(|x| formula_text_calls_udf(x, udfs))
        }
        CfRule::Expression { formula, .. } => formula_text_calls_udf(formula, udfs),
        CfRule::ColorScale { stops } => stops.iter().any(|(vk, _)| cf_value_calls_udf(vk, udfs)),
        CfRule::DataBar { min, max, .. } => cf_value_calls_udf(min, udfs) || cf_value_calls_udf(max, udfs),
        CfRule::IconSet { thresholds, .. } => thresholds.iter().any(|vk| cf_value_calls_udf(vk, udfs)),
        _ => false,
    }
}

fn udf_called_in_workbook(wb: &Workbook, udfs: &[String]) -> bool {
    if udfs.is_empty() {
        return false;
    }
    for sh in &wb.sheets {
        for (_, cell) in sh.cells.iter() {
            if let Some(f) = &cell.formula {
                let called = match f.expr() {
                    Some(expr) => expr_calls_udf(&expr, udfs),
                    None => formula_text_calls_udf(&f.text, udfs),
                };
                if called {
                    return true;
                }
            }
        }
        for t in &sh.tables {
            for col in &t.columns {
                if let Some(f) = &col.formula
                    && formula_text_calls_udf(f, udfs)
                {
                    return true;
                }
            }
        }
        for cf in &sh.cond_formats {
            if cf_rule_calls_udf(&cf.rule, udfs) {
                return true;
            }
        }
        for dv in &sh.validations {
            match dv.kind {
                ValidationKind::Any => {}
                ValidationKind::List => {
                    if dv.f1.trim_start().starts_with('=') && formula_text_calls_udf(&dv.f1, udfs) {
                        return true;
                    }
                }
                _ => {
                    if (!dv.f1.is_empty() && formula_text_calls_udf(&dv.f1, udfs))
                        || dv.f2.as_deref().is_some_and(|f2| !f2.is_empty() && formula_text_calls_udf(f2, udfs))
                    {
                        return true;
                    }
                }
            }
        }
    }
    for dn in &wb.names {
        if formula_text_calls_udf(&dn.formula, udfs) {
            return true;
        }
    }
    false
}
