//! Test support: builds password-encrypted workbooks in code, so tests here and in the crates
//! above (engine, UI) never need an encrypted file on disk. Compiled for this crate's tests and,
//! elsewhere, only with the `test-support` feature (a dev-dependency feature, never shipped).
//!
//! Salts and keys are fixed so the output is deterministic. This is not an encryptor for real
//! use: a fixed key protects nothing.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use aes::cipher::{BlockCipherEncrypt, KeyInit};

use crate::crypto::{
    BLOCK_KEY, BLOCK_VERIFIER_HASH, BLOCK_VERIFIER_INPUT, F_AES, F_CRYPTOAPI, Hash, PASSWORD_ENCRYPTOR, Params, SEGMENT, derive, iterated_hash,
    standard_key,
};

/// The spin count `encrypt_workbook` uses: Excel's default.
pub const SPIN_COUNT: u32 = 100_000;

const PASSWORD_SALT: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
const KEY_DATA_SALT: [u8; 16] = [16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31];
const SECRET_KEY: [u8; 32] =
    [64, 65, 66, 67, 68, 69, 70, 71, 72, 73, 74, 75, 76, 77, 78, 79, 80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 93, 94, 95];
const VERIFIER: [u8; 16] = [32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47];

/// `package` (normally an `.xlsx` zip) as Excel stores it with a password: Agile encryption
/// (AES-256, SHA-512) inside a compound file.
pub fn encrypt_workbook(package: &[u8], password: &str) -> Vec<u8> {
    let (info, encrypted) = encrypt_agile(package, password, SPIN_COUNT);
    compound_file(&[("EncryptionInfo", &info), ("EncryptedPackage", &encrypted)])
}

/// The same with Standard encryption (AES-128, SHA-1), as Excel 2007 wrote it.
pub fn encrypt_workbook_standard(package: &[u8], password: &str) -> Vec<u8> {
    let (info, encrypted) = encrypt_standard(package, password);
    compound_file(&[("EncryptionInfo", &info), ("EncryptedPackage", &encrypted)])
}

/// A version 3 compound file (512-byte sectors) holding `streams` under the root, laid out as
/// Excel lays it out: streams under 4096 bytes in the mini stream, larger ones in regular
/// sectors. Up to 109 FAT sectors (about 7 MB of streams).
pub fn compound_file(streams: &[(&str, &[u8])]) -> Vec<u8> {
    const SECTOR: usize = 512;
    const MINI: usize = 64;
    const CUTOFF: usize = 4096;
    const FREE: u32 = 0xFFFF_FFFF;
    const END: u32 = 0xFFFF_FFFE;
    const FAT_SECTOR: u32 = 0xFFFF_FFFD;
    let is_mini = |d: &[u8]| d.len() < CUTOFF;

    // The mini stream: small streams in 64-byte mini sectors, chained by the mini FAT.
    let mut container = vec![];
    let mut mini_fat: Vec<u32> = vec![];
    let mut mini_starts = vec![];
    for (_, d) in streams {
        if !is_mini(d) || d.is_empty() {
            mini_starts.push(END);
            continue;
        }
        let first = mini_fat.len();
        let n = d.len().div_ceil(MINI);
        for k in 0..n {
            mini_fat.push(if k + 1 == n { END } else { (first + k + 1) as u32 });
        }
        mini_starts.push(first as u32);
        container.extend_from_slice(d);
        container.resize((first + n) * MINI, 0);
    }

    // Regular-sector blobs, in order: directory, mini FAT, mini stream, then each large stream.
    let dir_len = (streams.len() + 1).div_ceil(4) * SECTOR;
    let mut blobs: Vec<Vec<u8>> = vec![vec![0; dir_len], mini_fat.iter().flat_map(|v| v.to_le_bytes()).collect(), container.clone()];
    blobs.extend(streams.iter().map(|(_, d)| if is_mini(d) { vec![] } else { d.to_vec() }));
    let counts: Vec<usize> = blobs.iter().map(|b| b.len().div_ceil(SECTOR)).collect();
    let body: usize = counts.iter().sum();
    let mut fat_sectors = 1;
    while fat_sectors * 128 < fat_sectors + body {
        fat_sectors += 1;
    }
    assert!(fat_sectors <= 109, "the test writer has no DIFAT sectors");
    let mut fat = vec![FREE; fat_sectors * 128];
    fat[..fat_sectors].fill(FAT_SECTOR);
    let mut starts = vec![];
    let mut next = fat_sectors;
    for &n in &counts {
        if n == 0 {
            starts.push(END);
            continue;
        }
        starts.push(next as u32);
        for k in 0..n {
            fat[next + k] = if k + 1 == n { END } else { (next + k + 1) as u32 };
        }
        next += n;
    }

    let put16 = |b: &mut [u8], at: usize, v: u16| b[at..at + 2].copy_from_slice(&v.to_le_bytes());
    let put32 = |b: &mut [u8], at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_le_bytes());
    // Directory: the root (owning the mini stream), then the streams chained as right siblings.
    let dir = &mut blobs[0];
    for k in 0..dir_len / 128 {
        for at in [68, 72, 76] {
            put32(dir, k * 128 + at, FREE);
        }
    }
    let mut entry = |k: usize, name: &str, kind: u8, start: u32, size: usize| {
        let e = k * 128;
        let units: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        dir[e..e + units.len()].copy_from_slice(&units);
        put16(dir, e + 64, units.len() as u16 + 2);
        dir[e + 66] = kind;
        dir[e + 67] = 1; // black
        if kind == 5 && !streams.is_empty() {
            put32(dir, e + 76, 1);
        }
        if kind == 2 && k < streams.len() {
            put32(dir, e + 72, k as u32 + 1);
        }
        put32(dir, e + 116, start);
        put32(dir, e + 120, size as u32);
    };
    entry(0, "Root Entry", 5, starts[2], container.len());
    for (k, (name, data)) in streams.iter().enumerate() {
        let start = if is_mini(data) { mini_starts[k] } else { starts[3 + k] };
        entry(k + 1, name, 2, start, data.len());
    }

    let mut out = vec![0u8; SECTOR * (1 + fat_sectors + body)];
    out[..8].copy_from_slice(&crate::cfb::SIGNATURE);
    put16(&mut out, 24, 0x3E); // minor version
    put16(&mut out, 26, 3); // major version
    put16(&mut out, 28, 0xFFFE); // byte order
    put16(&mut out, 30, 9); // 512-byte sectors
    put16(&mut out, 32, 6); // 64-byte mini sectors
    put32(&mut out, 44, fat_sectors as u32);
    put32(&mut out, 48, starts[0]);
    put32(&mut out, 56, CUTOFF as u32);
    put32(&mut out, 60, starts[1]); // first mini FAT sector (END when there is none)
    put32(&mut out, 64, counts[1] as u32);
    put32(&mut out, 68, END); // no DIFAT sectors
    for i in 0..109 {
        put32(&mut out, 76 + i * 4, if i < fat_sectors { i as u32 } else { FREE });
    }
    for (i, v) in fat.iter().enumerate() {
        put32(&mut out, SECTOR + i * 4, *v);
    }
    for (blob, start) in blobs.iter().zip(&starts) {
        if !blob.is_empty() {
            let at = SECTOR * (1 + *start as usize);
            out[at..at + blob.len()].copy_from_slice(blob);
        }
    }
    out
}

fn encrypt_block(key: &[u8], block: &mut [u8; 16]) {
    let b = aes::Block::cast_from_core_mut(block);
    match key.len() {
        16 => aes::Aes128::new_from_slice(key).unwrap().encrypt_block(b),
        32 => aes::Aes256::new_from_slice(key).unwrap().encrypt_block(b),
        n => panic!("no {n}-byte AES in the test encryptor"),
    }
}

fn pad(data: &[u8]) -> Vec<u8> {
    let mut v = data.to_vec();
    v.resize(data.len().div_ceil(16) * 16, 0);
    v
}

fn encrypt_ecb(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut v = pad(data);
    v.as_chunks_mut::<16>().0.iter_mut().for_each(|b| encrypt_block(key, b));
    v
}

fn encrypt_cbc(key: &[u8], iv: &[u8], data: &[u8]) -> Vec<u8> {
    let mut v = pad(data);
    let mut prev: [u8; 16] = iv.try_into().unwrap();
    for b in v.as_chunks_mut::<16>().0 {
        b.iter_mut().zip(prev).for_each(|(x, p)| *x ^= p);
        encrypt_block(key, b);
        prev = *b;
    }
    v
}

fn base64_encode(b: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in b.chunks(3) {
        let n = (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            s.push(if i <= c.len() { T[(n >> (18 - 6 * i)) as usize & 63] as char } else { '=' });
        }
    }
    s
}

fn package(size: usize, body: Vec<u8>) -> Vec<u8> {
    let mut p = (size as u64).to_le_bytes().to_vec();
    p.extend(body);
    p
}

/// The Agile XML descriptor: AES-256, SHA-512, a password encryptor salted with 0..16.
pub(crate) fn agile_info(password: &str, spin: u32) -> String {
    let key = Params { hash: Hash::Sha512, salt: PASSWORD_SALT.to_vec(), key_len: 32 };
    let h = iterated_hash(Hash::Sha512, password, &key.salt, spin);
    let iv = key.iv(None);
    let field = |block_key: &[u8], data: &[u8]| base64_encode(&encrypt_cbc(&derive(Hash::Sha512, &h, block_key, 32), &iv, data));
    let input = field(&BLOCK_VERIFIER_INPUT, &VERIFIER);
    let value = field(&BLOCK_VERIFIER_HASH, &Hash::Sha512.digest(&[&VERIFIER]));
    let secret = field(&BLOCK_KEY, &SECRET_KEY);
    let params = |salt: &[u8]| {
        format!(
            "saltSize=\"16\" blockSize=\"16\" keyBits=\"256\" hashSize=\"64\" cipherAlgorithm=\"AES\" cipherChaining=\"ChainingModeCBC\" hashAlgorithm=\"SHA512\" saltValue=\"{}\"",
            base64_encode(salt)
        )
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\r\n<encryption xmlns=\"http://schemas.microsoft.com/office/2006/encryption\" xmlns:p=\"http://schemas.microsoft.com/office/2006/keyEncryptor/password\"><keyData {}/><keyEncryptors><keyEncryptor uri=\"{PASSWORD_ENCRYPTOR}\"><p:encryptedKey spinCount=\"{spin}\" {} encryptedVerifierHashInput=\"{input}\" encryptedVerifierHashValue=\"{value}\" encryptedKeyValue=\"{secret}\"/></keyEncryptor></keyEncryptors></encryption>",
        params(&KEY_DATA_SALT),
        params(&PASSWORD_SALT),
    )
}

/// `EncryptionInfo` for an Agile descriptor: version 4.4, reserved 0x40, then the XML.
pub(crate) fn with_agile_header(xml: &str) -> Vec<u8> {
    let mut info = vec![4, 0, 4, 0, 0x40, 0, 0, 0];
    info.extend_from_slice(xml.as_bytes());
    info
}

/// `EncryptionInfo` and `EncryptedPackage` for `plain`, Agile (AES-256, SHA-512).
pub(crate) fn encrypt_agile(plain: &[u8], password: &str, spin: u32) -> (Vec<u8>, Vec<u8>) {
    let key_data = Params { hash: Hash::Sha512, salt: KEY_DATA_SALT.to_vec(), key_len: 32 };
    let mut body = vec![];
    for (i, segment) in plain.chunks(SEGMENT).enumerate() {
        body.extend(encrypt_cbc(&SECRET_KEY, &key_data.iv(Some(&(i as u32).to_le_bytes())), segment));
    }
    (with_agile_header(&agile_info(password, spin)), package(plain.len(), body))
}

/// `EncryptionInfo` and `EncryptedPackage` for `plain`, Standard (AES-128, SHA-1).
pub(crate) fn encrypt_standard(plain: &[u8], password: &str) -> (Vec<u8>, Vec<u8>) {
    let key = standard_key(password, &PASSWORD_SALT, 16);
    let mut header = vec![];
    for v in [F_CRYPTOAPI | F_AES, 0, 0x660E, 0x8004, 128, 0x18, 0, 0] {
        header.extend_from_slice(&u32::to_le_bytes(v));
    }
    header.extend("\0".encode_utf16().flat_map(u16::to_le_bytes));
    let mut info = vec![4, 0, 2, 0];
    info.extend_from_slice(&(F_CRYPTOAPI | F_AES).to_le_bytes());
    info.extend_from_slice(&(header.len() as u32).to_le_bytes());
    info.extend(header);
    info.extend_from_slice(&16u32.to_le_bytes());
    info.extend(PASSWORD_SALT);
    info.extend(encrypt_ecb(&key, &VERIFIER));
    info.extend_from_slice(&20u32.to_le_bytes());
    info.extend(encrypt_ecb(&key, &Hash::Sha1.digest(&[&VERIFIER])));
    (info, package(plain.len(), encrypt_ecb(&key, plain)))
}

/// Encodes `data` into a valid [MS-OVBA] compressed container using literal token groups
/// (`FlagByte = 0x00`), preserving exact byte length without trailing padding.
pub fn ovba_compress_literals(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x01];
    if data.is_empty() {
        out.extend_from_slice(&0xB000u16.to_le_bytes());
        out.push(0x00);
        return out;
    }
    for raw_chunk in data.chunks(3500) {
        let mut body = Vec::new();
        for group in raw_chunk.chunks(8) {
            body.push(0x00); // all 8 tokens are literal bytes
            body.extend_from_slice(group);
        }
        let header: u16 = 0xB000 | ((body.len() - 1) as u16 & 0x0FFF);
        out.extend_from_slice(&header.to_le_bytes());
        out.extend_from_slice(&body);
    }
    out
}

/// Builds a version-3 OLE2 compound file with a `VBA` child storage containing `vba_streams`.
pub fn vba_compound_file(vba_streams: &[(&str, &[u8])]) -> Vec<u8> {
    const SECTOR: usize = 512;
    const MINI: usize = 64;
    const CUTOFF: usize = 4096;
    const FREE: u32 = 0xFFFF_FFFF;
    const END: u32 = 0xFFFF_FFFE;
    const FAT_SECTOR: u32 = 0xFFFF_FFFD;
    let is_mini = |d: &[u8]| d.len() < CUTOFF;

    let mut container = vec![];
    let mut mini_fat: Vec<u32> = vec![];
    let mut mini_starts = vec![];
    for (_, d) in vba_streams {
        if !is_mini(d) || d.is_empty() {
            mini_starts.push(END);
            continue;
        }
        let first = mini_fat.len();
        let n = d.len().div_ceil(MINI);
        for k in 0..n {
            mini_fat.push(if k + 1 == n { END } else { (first + k + 1) as u32 });
        }
        mini_starts.push(first as u32);
        container.extend_from_slice(d);
        container.resize((first + n) * MINI, 0);
    }

    // Directory entries: 0 = Root Entry, 1 = VBA storage, 2.. = vba_streams.
    let dir_entries = 2 + vba_streams.len();
    let dir_len = dir_entries.div_ceil(4) * SECTOR;
    let mut blobs: Vec<Vec<u8>> = vec![vec![0; dir_len], mini_fat.iter().flat_map(|v| v.to_le_bytes()).collect(), container.clone()];
    blobs.extend(vba_streams.iter().map(|(_, d)| if is_mini(d) { vec![] } else { d.to_vec() }));
    let counts: Vec<usize> = blobs.iter().map(|b| b.len().div_ceil(SECTOR)).collect();
    let body: usize = counts.iter().sum();
    let mut fat_sectors = 1;
    while fat_sectors * 128 < fat_sectors + body {
        fat_sectors += 1;
    }
    assert!(fat_sectors <= 109);
    let mut fat = vec![FREE; fat_sectors * 128];
    fat[..fat_sectors].fill(FAT_SECTOR);
    let mut starts = vec![];
    let mut next = fat_sectors;
    for &n in &counts {
        if n == 0 {
            starts.push(END);
            continue;
        }
        starts.push(next as u32);
        for k in 0..n {
            fat[next + k] = if k + 1 == n { END } else { (next + k + 1) as u32 };
        }
        next += n;
    }

    let put16 = |b: &mut [u8], at: usize, v: u16| b[at..at + 2].copy_from_slice(&v.to_le_bytes());
    let put32 = |b: &mut [u8], at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_le_bytes());
    let dir = &mut blobs[0];
    for k in 0..dir_len / 128 {
        for at in [68, 72, 76] {
            put32(dir, k * 128 + at, FREE);
        }
    }
    let mut write_entry = |k: usize, name: &str, kind: u8, left: u32, right: u32, child: u32, start: u32, size: usize| {
        let e = k * 128;
        let units: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        dir[e..e + units.len()].copy_from_slice(&units);
        put16(dir, e + 64, units.len() as u16 + 2);
        dir[e + 66] = kind;
        dir[e + 67] = 1;
        put32(dir, e + 68, left);
        put32(dir, e + 72, right);
        put32(dir, e + 76, child);
        put32(dir, e + 116, start);
        put32(dir, e + 120, size as u32);
    };
    write_entry(0, "Root Entry", 5, FREE, FREE, 1, starts[2], container.len());
    write_entry(1, "VBA", 1, FREE, FREE, if vba_streams.is_empty() { FREE } else { 2 }, 0, 0);
    for (k, (name, data)) in vba_streams.iter().enumerate() {
        let idx = 2 + k;
        let right = if k + 1 < vba_streams.len() { (idx + 1) as u32 } else { FREE };
        let start = if is_mini(data) { mini_starts[k] } else { starts[3 + k] };
        write_entry(idx, name, 2, FREE, right, FREE, start, data.len());
    }

    let mut out = vec![0u8; SECTOR * (1 + fat_sectors + body)];
    out[..8].copy_from_slice(&crate::cfb::SIGNATURE);
    put16(&mut out, 24, 0x3E);
    put16(&mut out, 26, 3);
    put16(&mut out, 28, 0xFFFE);
    put16(&mut out, 30, 9);
    put16(&mut out, 32, 6);
    put32(&mut out, 44, fat_sectors as u32);
    put32(&mut out, 48, starts[0]);
    put32(&mut out, 56, CUTOFF as u32);
    put32(&mut out, 60, starts[1]);
    put32(&mut out, 64, counts[1] as u32);
    put32(&mut out, 68, END);
    for i in 0..109 {
        put32(&mut out, 76 + i * 4, if i < fat_sectors { i as u32 } else { FREE });
    }
    for (i, v) in fat.iter().enumerate() {
        put32(&mut out, SECTOR + i * 4, *v);
    }
    for (blob, start) in blobs.iter().zip(&starts) {
        if !blob.is_empty() {
            let at = SECTOR * (1 + *start as usize);
            out[at..at + blob.len()].copy_from_slice(blob);
        }
    }
    out
}

/// Builds a valid `vbaProject.bin` CFB image from `(module_name, is_document, vba_code)` tuples.
pub fn build_vba_project(modules: &[(&str, bool, &str)]) -> Vec<u8> {
    const PCODE_LEN: u32 = 16;
    let mut dir_raw = Vec::new();
    let tlv = |buf: &mut Vec<u8>, id: u16, payload: &[u8]| {
        buf.extend_from_slice(&id.to_le_bytes());
        buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        buf.extend_from_slice(payload);
    };
    // PROJECTSYSKIND (0x0001)
    tlv(&mut dir_raw, 0x0001, &1u32.to_le_bytes());
    // PROJECTCODEPAGE (0x0003) = 1252
    tlv(&mut dir_raw, 0x0003, &1252u16.to_le_bytes());
    // PROJECTVERSION (0x0009): [MS-OVBA] quirk: Reserved = 4 on disk, actual payload = 6 bytes!
    dir_raw.extend_from_slice(&0x0009u16.to_le_bytes());
    dir_raw.extend_from_slice(&4u32.to_le_bytes());
    dir_raw.extend_from_slice(&[1, 0, 0, 0, 2, 0]);
    // PROJECTMODULES (0x000F)
    tlv(&mut dir_raw, 0x000F, &(modules.len() as u16).to_le_bytes());

    let mut owned_streams: Vec<(String, Vec<u8>)> = Vec::new();
    for &(name, is_doc, src) in modules {
        tlv(&mut dir_raw, 0x0019, name.as_bytes()); // MODULENAME
        let utf16: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        // MODULESTREAMNAME (0x001A) + unicode sub-record (0x0032)
        tlv(&mut dir_raw, 0x001A, name.as_bytes());
        tlv(&mut dir_raw, 0x0032, &utf16);
        // MODULEOFFSET (0x0031)
        tlv(&mut dir_raw, 0x0031, &PCODE_LEN.to_le_bytes());
        // MODULETYPE: 0x0022 Document vs 0x0021 Procedural
        tlv(&mut dir_raw, if is_doc { 0x0022 } else { 0x0021 }, &[]);
        // MODULEEND (0x002B)
        tlv(&mut dir_raw, 0x002B, &[]);

        let full_src = format!("Attribute VB_Name = \"{name}\"\r\n{src}");
        let mut mod_stream = vec![0xCC; PCODE_LEN as usize];
        mod_stream.extend(ovba_compress_literals(full_src.as_bytes()));
        owned_streams.push((name.to_string(), mod_stream));
    }
    // PROJECTEND (0x0010)
    tlv(&mut dir_raw, 0x0010, &[]);

    let dir_compressed = ovba_compress_literals(&dir_raw);
    let mut all: Vec<(&str, &[u8])> = vec![("dir", &dir_compressed)];
    for (n, b) in &owned_streams {
        all.push((n.as_str(), b.as_slice()));
    }
    vba_compound_file(&all)
}

/// Builds a synthetic in-memory `.xlsm` matching the architecture of `BANG GIA 16.11.xlsm`:
/// - `ThisWorkbook` + sheet `"ntin"` (`codeName="Sheet1"`, frozen Row 1) + hidden `"Sheet2"` (`codeName="Sheet3"`)
/// - Degenerate `TextBox1` (`4×8` at Row 1) + non-degenerate `TextBox2` (`520×78` at Rows 2..6, `linkedCell="B3"`)
/// - Table `"BANG"` (`A7:D11`) with `<customFilter val="**"/>`, initially hidden row 8, and `BANG[[#This Row],[GIÁ]]*90%`
/// - `vbaProject.bin` with `Sheet1` (`TextBox2_Change` `.AutoFilter` with `_` continuation) + unused `Module1.ExtractNumber` UDF
pub fn synthetic_search_xlsm(extra_module: Option<(&str, bool, &str)>, extra_formula_g1: Option<&str>) -> Vec<u8> {
    let sheet1_vba = concat!(
        "Private Sub TextBox2_Change()\r\n",
        "    ' Live substring filter\r\n",
        "    ActiveSheet.ListObjects(\"bang\").Range.AutoFilter Field:=2, _\r\n",
        "        Criteria1:=\"*\" & [b3] & \"*\", Operator:=xlFilterValues\r\n",
        "End Sub\r\n",
    );
    let module1_vba = concat!(
        "Function ExtractNumber(rCell As Range)\r\n",
        "    ExtractNumber = 42\r\n",
        "End Function\r\n",
    );
    let mut mods = vec![
        ("ThisWorkbook", true, ""),
        ("Sheet1", true, sheet1_vba),
        ("Sheet3", true, ""),
        ("Module1", false, module1_vba),
    ];
    if let Some(m) = extra_module {
        if let Some(pos) = mods.iter().position(|x| x.0.eq_ignore_ascii_case(m.0)) {
            mods[pos] = m;
        } else {
            mods.push(m);
        }
    }
    let vba_bin = build_vba_project(&mods);

    let g1_xml = match extra_formula_g1 {
        Some(f) => format!("<c r=\"G1\"><f>{}</f></c>", f.trim_start_matches('=')),
        None => String::new(),
    };

    let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Default Extension="vml" ContentType="application/vnd.openxmlformats-officedocument.vmlDrawing"/>
  <Default Extension="bin" ContentType="application/vnd.ms-office.vbaProject"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.ms-excel.sheet.macroEnabled.main+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/tables/table1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.table+xml"/>
  <Override PartName="/xl/activeX/activeX1.xml" ContentType="application/vnd.ms-office.activeX+xml"/>
  <Override PartName="/xl/activeX/activeX2.xml" ContentType="application/vnd.ms-office.activeX+xml"/>
</Types>"#;

    let root_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;

    let workbook_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <workbookPr codeName="ThisWorkbook"/>
  <sheets>
    <sheet name="ntin" sheetId="1" r:id="rId1"/>
    <sheet name="Sheet2" sheetId="2" state="hidden" r:id="rId2"/>
  </sheets>
</workbook>"#;

    let workbook_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/>
  <Relationship Id="rId3" Type="http://schemas.microsoft.com/office/2006/relationships/vbaProject" Target="vbaProject.bin"/>
  <Relationship Id="rId4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
</Relationships>"#;

    let styles_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts>
  <fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills>
  <borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>
  <cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs>
  <cellXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/></cellXfs>
</styleSheet>"#;

    let sheet1_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
           xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
           xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006"
           xmlns:x14="http://schemas.microsoft.com/office/spreadsheetml/2009/9/main">
  <sheetPr codeName="Sheet1"/>
  <sheetViews>
    <sheetView workbookViewId="0">
      <pane ySplit="1" topLeftCell="A2" activePane="bottomLeft" state="frozen"/>
      <selection pane="bottomLeft" activeCell="C7" sqref="C7"/>
    </sheetView>
  </sheetViews>
  <sheetData>
    <row r="1"><c r="A1" t="inlineStr"><is><t>BẢNG BÁO GIÁ</t></is></c>{g1_xml}</row>
    <row r="3"><c r="B3" t="inlineStr"><is><t></t></is></c></row>
    <row r="7">
      <c r="A7" t="inlineStr"><is><t>MÃ</t></is></c>
      <c r="B7" t="inlineStr"><is><t>TÊN HÀNG</t></is></c>
      <c r="C7" t="inlineStr"><is><t>GIÁ</t></is></c>
      <c r="D7" t="inlineStr"><is><t>KM</t></is></c>
    </row>
    <row r="8" hidden="1">
      <c r="A8" t="inlineStr"><is><t>SP01</t></is></c>
      <c r="B8" t="inlineStr"><is><t>iPhone 15 Pro Max</t></is></c>
      <c r="C8"><v>30000</v></c>
      <c r="D8"><f>BANG[[#This Row],[GIÁ]]*90%</f><v>27000</v></c>
    </row>
    <row r="9">
      <c r="A9" t="inlineStr"><is><t>SP02</t></is></c>
      <c r="B9" t="inlineStr"><is><t>Samsung Galaxy S24</t></is></c>
      <c r="C9"><v>22000</v></c>
      <c r="D9"><f>BANG[[#This Row],[GIÁ]]*90%</f><v>19800</v></c>
    </row>
    <row r="10">
      <c r="A10" t="inlineStr"><is><t>SP03</t></is></c>
      <c r="B10" t="inlineStr"><is><t>Ốp lưng iPhone Silicon</t></is></c>
      <c r="C10"><v>500</v></c>
      <c r="D10"><f>BANG[[#This Row],[GIÁ]]*90%</f><v>450</v></c>
    </row>
    <row r="11">
      <c r="A11" t="inlineStr"><is><t>SP04</t></is></c>
      <c r="B11" t="inlineStr"><is><t>Tai nghe AirPods Pro</t></is></c>
      <c r="C11"><v>5500</v></c>
      <c r="D11"><f>BANG[[#This Row],[GIÁ]]*90%</f><v>4950</v></c>
    </row>
  </sheetData>
  <legacyDrawing r:id="rId4"/>
  <controls>
    <mc:AlternateContent>
      <mc:Choice Requires="x14">
        <control shapeId="1025" r:id="rId2" name="TextBox1">
          <controlPr linkedCell="B3" autoFill="0" autoLine="0">
            <anchor moveWithCells="1">
              <from><xdr:col xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing">0</xdr:col><xdr:colOff xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing">0</xdr:colOff><xdr:row xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing">0</xdr:row><xdr:rowOff xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing">0</xdr:rowOff></from>
              <to><xdr:col xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing">0</xdr:col><xdr:colOff xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing">57150</xdr:colOff><xdr:row xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing">0</xdr:row><xdr:rowOff xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing">104775</xdr:rowOff></to>
            </anchor>
          </controlPr>
        </control>
      </mc:Choice>
    </mc:AlternateContent>
    <mc:AlternateContent>
      <mc:Choice Requires="x14">
        <control shapeId="1026" r:id="rId3" name="TextBox2">
          <controlPr linkedCell="B3" autoFill="0" autoLine="0">
            <anchor moveWithCells="1">
              <from><xdr:col xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing">0</xdr:col><xdr:colOff xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing">38100</xdr:colOff><xdr:row xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing">1</xdr:row><xdr:rowOff xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing">30480</xdr:rowOff></from>
              <to><xdr:col xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing">3</xdr:col><xdr:colOff xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing">254000</xdr:colOff><xdr:row xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing">5</xdr:row><xdr:rowOff xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing">76200</xdr:rowOff></to>
            </anchor>
          </controlPr>
        </control>
      </mc:Choice>
    </mc:AlternateContent>
  </controls>
  <tableParts count="1">
    <tablePart r:id="rId1"/>
  </tableParts>
</worksheet>"#
    );

    let sheet1_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/table" Target="../tables/table1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/control" Target="../activeX/activeX1.xml"/>
  <Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/control" Target="../activeX/activeX2.xml"/>
  <Relationship Id="rId4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/vmlDrawing" Target="../drawings/vmlDrawing1.vml"/>
</Relationships>"#;

    let vml_xml = r#"<xml xmlns:v="urn:schemas-microsoft-com:vml" xmlns:o="urn:schemas-microsoft-com:office:office" xmlns:x="urn:schemas-microsoft-com:office:excel">
  <v:shape id="TextBox1" o:spid="_x0000_s1025">
    <x:ClientData ObjectType="Pict">
      <x:Anchor>0, 0, 0, 0, 0, 6, 0, 11</x:Anchor>
      <x:FmlaLink>B3</x:FmlaLink>
    </x:ClientData>
  </v:shape>
  <v:shape id="TextBox2" o:spid="_x0000_s1026">
    <x:ClientData ObjectType="Pict">
      <x:Anchor>0, 4, 1, 4, 3, 20, 5, 10</x:Anchor>
      <x:FmlaLink>B3</x:FmlaLink>
    </x:ClientData>
  </v:shape>
</xml>"#;

    let sheet2_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetPr codeName="Sheet3"/>
  <sheetData/>
</worksheet>"#;

    let table1_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<table xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" id="1" name="BANG" displayName="BANG" ref="A7:D11" totalsRowShown="0">
  <autoFilter ref="A7:D11">
    <filterColumn colId="1">
      <customFilters>
        <customFilter val="**"/>
      </customFilters>
    </filterColumn>
  </autoFilter>
  <tableColumns count="4">
    <tableColumn id="1" name="MÃ"/>
    <tableColumn id="2" name="TÊN HÀNG"/>
    <tableColumn id="3" name="GIÁ"/>
    <tableColumn id="4" name="KM">
      <calculatedColumnFormula>BANG[[#This Row],[GIÁ]]*90%</calculatedColumnFormula>
    </tableColumn>
  </tableColumns>
  <tableStyleInfo name="TableStyleMedium2" showFirstColumn="0" showLastColumn="0" showRowStripes="1" showColumnStripes="0"/>
</table>"#;

    let activex_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<ax:ocx xmlns:ax="http://schemas.microsoft.com/office/2006/activeX" ax:classid="{8BD21D10-EC42-11CE-9E0D-00AA006002F3}" ax:persistence="persistPropertyBag"/>"#;

    let mut zip = crate::package::ZipOut::new();
    zip.add("[Content_Types].xml", content_types.as_bytes()).unwrap();
    zip.add("_rels/.rels", root_rels.as_bytes()).unwrap();
    zip.add("xl/workbook.xml", workbook_xml.as_bytes()).unwrap();
    zip.add("xl/_rels/workbook.xml.rels", workbook_rels.as_bytes()).unwrap();
    zip.add("xl/styles.xml", styles_xml.as_bytes()).unwrap();
    zip.add("xl/vbaProject.bin", &vba_bin).unwrap();
    zip.add("xl/worksheets/sheet1.xml", sheet1_xml.as_bytes()).unwrap();
    zip.add("xl/worksheets/_rels/sheet1.xml.rels", sheet1_rels.as_bytes()).unwrap();
    zip.add("xl/worksheets/sheet2.xml", sheet2_xml.as_bytes()).unwrap();
    zip.add("xl/tables/table1.xml", table1_xml.as_bytes()).unwrap();
    zip.add("xl/drawings/vmlDrawing1.vml", vml_xml.as_bytes()).unwrap();
    zip.add("xl/activeX/activeX1.xml", activex_xml.as_bytes()).unwrap();
    zip.add("xl/activeX/activeX2.xml", activex_xml.as_bytes()).unwrap();
    zip.finish().unwrap()
}
