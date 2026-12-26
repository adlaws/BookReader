//! MOBI / AZW / AZW3 / PRC (Mobipocket and Kindle) parser.
//!
//! Reads the PalmDB container, decompresses the text records (PalmDOC LZ77 or HUFF/CDIC),
//! and turns the lenient Mobipocket HTML into sentences, chapter HTML and a table of contents.
//! Embedded images are served straight from their PalmDB records via the `mobi` media kind.
//!
//! Limitations: DRM-protected and Topaz books are rejected; KF8 (AZW3) text is read in stored
//! order without skeleton/fragment reassembly, and its NCX index is not parsed (the TOC falls
//! back to headings or sections).

use super::epub::{decode_html_entity, detect_raster_ext, emit_epub_text_block};
use super::media_url;
use super::txt::{escape_html, parse_txt_text};
use crate::models::{BookMeta, ChapterHtml, DocumentPayload, SentenceItem, TocEntry};
use std::borrow::Cow;
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

const PALMDB_HEADER_LEN: usize = 78;
const NO_INDEX: u32 = 0xFFFF_FFFF;
const COMPRESSION_NONE: u16 = 1;
const COMPRESSION_PALMDOC: u16 = 2;
const COMPRESSION_HUFF_CDIC: u16 = 17480;
const MAX_RECORD_BYTES: u64 = 64 * 1024 * 1024;
const MAX_TEXT_BYTES: usize = 256 * 1024 * 1024;
/// Upper bound for one decompressed text record (nominally 4096 bytes).
const MAX_DECOMPRESSED_RECORD_BYTES: usize = 1024 * 1024;
const MAX_HUFF_DEPTH: usize = 32;
/// Paragraphs at most this long can name a chapter that has no heading.
const MAX_FALLBACK_TITLE_CHARS: usize = 80;

// ── PalmDB container ────────────────────────────────────────────────────────

struct PalmDb {
    kind: [u8; 8],
    name: Vec<u8>,
    offsets: Vec<u64>,
    file_len: u64,
}

impl PalmDb {
    fn read<R: Read + Seek>(r: &mut R) -> Result<Self, String> {
        let file_len = r
            .seek(SeekFrom::End(0))
            .map_err(|e| format!("Failed reading MOBI: {e}"))?;
        r.seek(SeekFrom::Start(0))
            .map_err(|e| format!("Failed reading MOBI: {e}"))?;
        let mut header = [0u8; PALMDB_HEADER_LEN];
        r.read_exact(&mut header)
            .map_err(|_| "Not a valid MOBI file (truncated header)".to_string())?;
        if header.starts_with(b"TPZ") {
            return Err("Topaz Kindle books are not supported".to_string());
        }
        let count = be16(&header, 76) as usize;
        if count == 0 {
            return Err("Not a valid MOBI file (no records)".to_string());
        }
        let mut table = vec![0u8; count * 8];
        r.read_exact(&mut table)
            .map_err(|_| "Not a valid MOBI file (truncated record table)".to_string())?;
        let offsets = (0..count).map(|i| be32(&table, i * 8) as u64).collect();
        let name_end = header[..32].iter().position(|&b| b == 0).unwrap_or(32);
        let mut kind = [0u8; 8];
        kind.copy_from_slice(&header[60..68]);
        Ok(Self {
            kind,
            name: header[..name_end].to_vec(),
            offsets,
            file_len,
        })
    }

    fn record_range(&self, idx: usize) -> Option<(u64, u64)> {
        let start = *self.offsets.get(idx)?;
        let end = self.offsets.get(idx + 1).copied().unwrap_or(self.file_len);
        (start <= end && end <= self.file_len).then_some((start, end))
    }

    fn read_record_prefix<R: Read + Seek>(
        &self,
        r: &mut R,
        idx: usize,
        max_len: u64,
    ) -> Result<Vec<u8>, String> {
        let (start, end) = self
            .record_range(idx)
            .ok_or_else(|| format!("MOBI record {idx} is missing or invalid"))?;
        let len = (end - start).min(max_len);
        let mut buf = vec![0u8; len as usize];
        r.seek(SeekFrom::Start(start))
            .and_then(|_| r.read_exact(&mut buf))
            .map_err(|e| format!("Failed reading MOBI record {idx}: {e}"))?;
        Ok(buf)
    }

    fn read_record<R: Read + Seek>(&self, r: &mut R, idx: usize) -> Result<Vec<u8>, String> {
        let (start, end) = self
            .record_range(idx)
            .ok_or_else(|| format!("MOBI record {idx} is missing or invalid"))?;
        if end - start > MAX_RECORD_BYTES {
            return Err(format!("MOBI record {idx} is too large"));
        }
        self.read_record_prefix(r, idx, MAX_RECORD_BYTES)
    }
}

fn be16(b: &[u8], off: usize) -> u16 {
    b.get(off..off + 2)
        .map(|s| u16::from_be_bytes([s[0], s[1]]))
        .unwrap_or(0)
}

fn be32(b: &[u8], off: usize) -> u32 {
    b.get(off..off + 4)
        .map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
        .unwrap_or(0)
}

/// Reads a big-endian u64, treating bytes past the end of `b` as zero.
fn be64_padded(b: &[u8], off: usize) -> u64 {
    let mut v = 0u64;
    for i in 0..8 {
        v = (v << 8) | u64::from(b.get(off + i).copied().unwrap_or(0));
    }
    v
}

// ── Record 0 headers ────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextEncoding {
    Utf8,
    Cp1252,
}

struct MobiHeader {
    compression: u16,
    text_length: usize,
    text_records: usize,
    encoding: TextEncoding,
    /// `false` for plain PalmDOC (`TEXtREAd`) books whose text is not HTML.
    is_html: bool,
    title: Option<String>,
    first_image: Option<usize>,
    huff: (usize, usize),
    extra_flags: u16,
    fdst: Option<usize>,
    cover: Option<usize>,
    thumbnail: Option<usize>,
}

fn parse_header(db: &PalmDb, rec0: &[u8]) -> Result<MobiHeader, String> {
    let is_mobi_db = &db.kind == b"BOOKMOBI";
    if !is_mobi_db && &db.kind != b"TEXtREAd" {
        return Err("Not a MOBI/PRC e-book (unrecognised PalmDB type)".to_string());
    }
    if rec0.len() < 16 {
        return Err("Not a valid MOBI file (truncated record 0)".to_string());
    }
    if be16(rec0, 12) != 0 {
        return Err(
            "This book is DRM-protected and can't be opened. Only DRM-free MOBI/AZW books are supported."
                .to_string(),
        );
    }
    let compression = be16(rec0, 0);
    if !matches!(
        compression,
        COMPRESSION_NONE | COMPRESSION_PALMDOC | COMPRESSION_HUFF_CDIC
    ) {
        return Err(format!("Unsupported MOBI compression type {compression}"));
    }

    let palm_name = Some(decode_text(&db.name, TextEncoding::Cp1252))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut header = MobiHeader {
        compression,
        text_length: be32(rec0, 4) as usize,
        text_records: be16(rec0, 8) as usize,
        encoding: TextEncoding::Cp1252,
        is_html: false,
        title: palm_name,
        first_image: None,
        huff: (0, 0),
        extra_flags: 0,
        fdst: None,
        cover: None,
        thumbnail: None,
    };
    if rec0.get(16..20) != Some(b"MOBI".as_slice()) {
        return Ok(header);
    }

    let header_len = be32(rec0, 20) as usize;
    header.is_html = true;
    if be32(rec0, 28) == 65001 {
        header.encoding = TextEncoding::Utf8;
    }
    let version = be32(rec0, 36);
    let name_off = be32(rec0, 0x54) as usize;
    let name_len = be32(rec0, 0x58) as usize;
    if let Some(raw) = rec0.get(name_off..name_off.saturating_add(name_len)) {
        let full = decode_text(raw, header.encoding).trim().to_string();
        if !full.is_empty() {
            header.title = Some(full);
        }
    }
    header.first_image = match be32(rec0, 0x6C) {
        0 | NO_INDEX => None,
        idx => Some(idx as usize),
    };
    header.huff = (be32(rec0, 0x70) as usize, be32(rec0, 0x74) as usize);
    if header_len >= 0xE4 {
        header.extra_flags = be16(rec0, 0xF2);
    }
    if version >= 8 && be32(rec0, 0xC4) > 1 && be32(rec0, 0xC0) != NO_INDEX {
        header.fdst = Some(be32(rec0, 0xC0) as usize);
    }

    if be32(rec0, 0x80) & 0x40 != 0 {
        parse_exth(rec0, 16 + header_len, &mut header);
    }
    Ok(header)
}

fn parse_exth(rec0: &[u8], base: usize, header: &mut MobiHeader) {
    if rec0.get(base..base + 4) != Some(b"EXTH".as_slice()) {
        return;
    }
    let count = be32(rec0, base + 8);
    let mut pos = base + 12;
    for _ in 0..count {
        let kind = be32(rec0, pos);
        let len = be32(rec0, pos + 4) as usize;
        let Some(data) = (len >= 8).then(|| rec0.get(pos + 8..pos + len)).flatten() else {
            break;
        };
        let image_offset = || match be32(data, 0) {
            NO_INDEX => None,
            off => header.first_image.map(|first| first + off as usize),
        };
        match kind {
            503 => {
                let title = decode_text(data, header.encoding).trim().to_string();
                if !title.is_empty() {
                    header.title = Some(title);
                }
            }
            201 => header.cover = image_offset(),
            202 => header.thumbnail = image_offset(),
            _ => {}
        }
        pos += len;
    }
}

// ── Text decompression ──────────────────────────────────────────────────────

/// Size of the trailing entries Mobipocket appends to each text record (see `extra_flags`).
fn trailing_entries_size(data: &[u8], extra_flags: u16) -> usize {
    let mut num = 0usize;
    let mut flags = extra_flags >> 1;
    while flags != 0 {
        if flags & 1 != 0 && num < data.len() {
            let end = data.len() - num;
            let mut size = 0usize;
            for &v in &data[end.saturating_sub(4)..end] {
                if v & 0x80 != 0 {
                    size = 0;
                }
                size = (size << 7) | usize::from(v & 0x7F);
            }
            num += size;
        }
        flags >>= 1;
    }
    if extra_flags & 1 != 0 && num < data.len() {
        num += usize::from(data[data.len() - num - 1] & 0x3) + 1;
    }
    num.min(data.len())
}

/// PalmDOC LZ77 decompression. Invalid back-references are skipped rather than failing.
fn palmdoc_decompress(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len() * 2);
    let mut i = 0usize;
    while i < src.len() {
        let c = src[i];
        i += 1;
        match c {
            1..=8 => {
                let end = (i + usize::from(c)).min(src.len());
                out.extend_from_slice(&src[i..end]);
                i = end;
            }
            0x80..=0xBF => {
                let Some(&low) = src.get(i) else { break };
                i += 1;
                let pair = (u16::from(c) << 8) | u16::from(low);
                let dist = usize::from((pair >> 3) & 0x7FF);
                let len = usize::from(pair & 0x7) + 3;
                if dist == 0 || dist > out.len() {
                    continue;
                }
                let start = out.len() - dist;
                for k in 0..len {
                    out.push(out[start + k]);
                }
            }
            0xC0..=0xFF => {
                out.push(b' ');
                out.push(c ^ 0x80);
            }
            _ => out.push(c),
        }
    }
    out
}

/// Mobipocket HUFF/CDIC Huffman decompressor (format as documented by calibre's `huffcdic`).
struct HuffDecoder {
    dict1: Vec<(u32, bool, u64)>,
    mincode: [u64; 33],
    maxcode: [u64; 33],
    dictionary: Vec<Option<(Vec<u8>, bool)>>,
}

impl HuffDecoder {
    fn new(huff: &[u8], cdics: &[Vec<u8>]) -> Result<Self, String> {
        let invalid = || "Invalid MOBI HUFF/CDIC compression data".to_string();
        if !huff.starts_with(b"HUFF\0\0\0\x18") {
            return Err(invalid());
        }
        let off1 = be32(huff, 8) as usize;
        let off2 = be32(huff, 12) as usize;
        if huff.len() < off1 + 256 * 4 || huff.len() < off2 + 64 * 4 {
            return Err(invalid());
        }
        let mut dict1 = Vec::with_capacity(256);
        for i in 0..256 {
            let v = be32(huff, off1 + i * 4);
            let codelen = v & 0x1F;
            if codelen == 0 {
                return Err(invalid());
            }
            let maxcode = ((u64::from(v >> 8) + 1) << (32 - codelen)) - 1;
            dict1.push((codelen, v & 0x80 != 0, maxcode));
        }
        let mut mincode = [0u64; 33];
        let mut maxcode = [0u64; 33];
        maxcode[0] = (1u64 << 32) - 1;
        for codelen in 1..=32usize {
            let base = off2 + (codelen - 1) * 8;
            mincode[codelen] = u64::from(be32(huff, base)) << (32 - codelen);
            maxcode[codelen] = ((u64::from(be32(huff, base + 4)) + 1) << (32 - codelen)) - 1;
        }

        let mut dictionary = Vec::new();
        for cdic in cdics {
            if !cdic.starts_with(b"CDIC\0\0\0\x10") {
                return Err(invalid());
            }
            let phrases = be32(cdic, 8) as usize;
            let bits = be32(cdic, 12);
            if bits > 31 {
                return Err(invalid());
            }
            let n = (1usize << bits).min(phrases.saturating_sub(dictionary.len()));
            for j in 0..n {
                let off = be16(cdic, 16 + j * 2) as usize;
                let blen = be16(cdic, 16 + off);
                let len = usize::from(blen & 0x7FFF);
                let slice = cdic.get(18 + off..18 + off + len).ok_or_else(invalid)?;
                dictionary.push(Some((slice.to_vec(), blen & 0x8000 != 0)));
            }
        }
        Ok(Self {
            dict1,
            mincode,
            maxcode,
            dictionary,
        })
    }

    fn unpack(&mut self, data: &[u8], depth: usize) -> Result<Vec<u8>, String> {
        let invalid = || "Corrupt MOBI HUFF/CDIC text record".to_string();
        if depth > MAX_HUFF_DEPTH {
            return Err(invalid());
        }
        let mut out = Vec::new();
        let mut bits_left = data.len() as i64 * 8;
        let mut pos = 0usize;
        let mut x = be64_padded(data, pos);
        let mut n: i64 = 32;
        loop {
            if n <= 0 {
                pos += 4;
                x = be64_padded(data, pos);
                n += 32;
            }
            let code = (x >> n) & 0xFFFF_FFFF;
            let (mut codelen, term, mut maxcode) = self.dict1[(code >> 24) as usize];
            if !term {
                while codelen <= 32 && code < self.mincode[codelen as usize] {
                    codelen += 1;
                }
                if codelen > 32 {
                    return Err(invalid());
                }
                maxcode = self.maxcode[codelen as usize];
            }
            n -= i64::from(codelen);
            bits_left -= i64::from(codelen);
            if bits_left < 0 {
                break;
            }
            let r = (maxcode.wrapping_sub(code) >> (32 - codelen)) as usize;
            // Taking the entry out doubles as cycle detection for self-referencing phrases.
            let (phrase, done) = self
                .dictionary
                .get_mut(r)
                .and_then(Option::take)
                .ok_or_else(invalid)?;
            let phrase = if done {
                phrase
            } else {
                self.unpack(&phrase, depth + 1)?
            };
            out.extend_from_slice(&phrase);
            self.dictionary[r] = Some((phrase, true));
            if out.len() > MAX_DECOMPRESSED_RECORD_BYTES {
                return Err(invalid());
            }
        }
        Ok(out)
    }
}

fn read_raw_text<R: Read + Seek>(
    db: &PalmDb,
    r: &mut R,
    header: &MobiHeader,
) -> Result<Vec<u8>, String> {
    let mut huff = if header.compression == COMPRESSION_HUFF_CDIC {
        let (first, count) = header.huff;
        if count == 0 {
            return Err("Invalid MOBI HUFF/CDIC compression data".to_string());
        }
        let huff_rec = db.read_record(r, first)?;
        let cdics = (1..count)
            .map(|i| db.read_record(r, first + i))
            .collect::<Result<Vec<_>, _>>()?;
        Some(HuffDecoder::new(&huff_rec, &cdics)?)
    } else {
        None
    };

    let mut text = Vec::with_capacity(header.text_length.min(MAX_TEXT_BYTES));
    for idx in 1..=header.text_records {
        let record = match db.read_record(r, idx) {
            Ok(rec) => rec,
            // Salvage what we have from a truncated file.
            Err(_) if !text.is_empty() => break,
            Err(e) => return Err(e),
        };
        let data = &record[..record.len() - trailing_entries_size(&record, header.extra_flags)];
        match (&mut huff, header.compression) {
            (Some(decoder), _) => text.extend(decoder.unpack(data, 0)?),
            (None, COMPRESSION_PALMDOC) => text.extend(palmdoc_decompress(data)),
            _ => text.extend_from_slice(data),
        }
        if text.len() > MAX_TEXT_BYTES {
            return Err("MOBI text is too large".to_string());
        }
    }
    if header.text_length > 0 && text.len() > header.text_length {
        text.truncate(header.text_length);
    }

    // KF8 stores CSS/SVG flows after the main HTML; FDST section 0 is the book text.
    if let Some(fdst_idx) = header.fdst
        && let Ok(fdst) = db.read_record(r, fdst_idx)
        && fdst.starts_with(b"FDST")
    {
        let end = be32(&fdst, be32(&fdst, 4) as usize + 4) as usize;
        if end > 0 && end < text.len() {
            text.truncate(end);
        }
    }
    Ok(text)
}

// ── Text decoding ───────────────────────────────────────────────────────────

const CP1252_HIGH: [char; 32] = [
    '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8D}', 'Ž', '\u{8F}',
    '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9D}', 'ž', 'Ÿ',
];

fn decode_text(bytes: &[u8], encoding: TextEncoding) -> String {
    match encoding {
        TextEncoding::Utf8 => String::from_utf8_lossy(bytes).into_owned(),
        TextEncoding::Cp1252 => bytes
            .iter()
            .map(|&b| match b {
                0x80..=0x9F => CP1252_HIGH[usize::from(b - 0x80)],
                _ => char::from(b),
            })
            .collect(),
    }
}

fn decode_entities(s: &str) -> Cow<'_, str> {
    if !s.contains('&') {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let decoded = rest[1..]
            .find(';')
            .filter(|&semi| semi > 0 && semi <= 16)
            .and_then(|semi| {
                let name = &rest[1..1 + semi];
                let ch: Option<Cow<'static, str>> = match name {
                    "amp" => Some("&".into()),
                    "lt" => Some("<".into()),
                    "gt" => Some(">".into()),
                    "quot" => Some("\"".into()),
                    "apos" => Some("'".into()),
                    _ => {
                        if let Some(num) = name.strip_prefix('#') {
                            let code = match num.strip_prefix(['x', 'X']) {
                                Some(hex) => u32::from_str_radix(hex, 16).ok(),
                                None => num.parse::<u32>().ok(),
                            };
                            code.and_then(char::from_u32).map(|c| c.to_string().into())
                        } else {
                            decode_html_entity(name).map(Cow::Borrowed)
                        }
                    }
                };
                ch.map(|c| (c, semi + 2))
            });
        match decoded {
            Some((text, consumed)) => {
                out.push_str(&text);
                rest = &rest[consumed..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

// ── Lenient HTML tokenizer ──────────────────────────────────────────────────

#[derive(Debug)]
enum Token<'a> {
    Text(usize, &'a [u8]),
    Start {
        pos: usize,
        name: String,
        attrs: Vec<(String, String)>,
    },
    End(String),
}

struct Tokenizer<'a> {
    src: &'a [u8],
    pos: usize,
    encoding: TextEncoding,
}

fn find_bytes(hay: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    hay.get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| p + from)
}

fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b':' | b'-' | b'_')
}

impl<'a> Tokenizer<'a> {
    fn skip_to_gt(&mut self, from: usize) {
        self.pos = find_bytes(self.src, from, b">").map_or(self.src.len(), |p| p + 1);
    }

    fn read_name(&mut self, from: usize) -> String {
        let mut i = from;
        while i < self.src.len() && is_name_byte(self.src[i]) {
            i += 1;
        }
        self.pos = i;
        String::from_utf8_lossy(&self.src[from..i]).to_ascii_lowercase()
    }

    fn read_attrs(&mut self) -> Vec<(String, String)> {
        let s = self.src;
        let mut attrs = Vec::new();
        let mut i = self.pos;
        while i < s.len() {
            match s[i] {
                b'>' => {
                    i += 1;
                    break;
                }
                b if b.is_ascii_whitespace() || b == b'/' => i += 1,
                _ => {
                    let start = i;
                    while i < s.len() && !s[i].is_ascii_whitespace() && !b"=>/".contains(&s[i]) {
                        i += 1;
                    }
                    if i == start {
                        i += 1;
                        continue;
                    }
                    let name = String::from_utf8_lossy(&s[start..i]).to_ascii_lowercase();
                    while i < s.len() && s[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    let mut value = String::new();
                    if s.get(i) == Some(&b'=') {
                        i += 1;
                        while i < s.len() && s[i].is_ascii_whitespace() {
                            i += 1;
                        }
                        let (vstart, vend, next) = match s.get(i) {
                            Some(&q @ (b'"' | b'\'')) => {
                                let end = s[i + 1..]
                                    .iter()
                                    .position(|&b| b == q)
                                    .map_or(s.len(), |p| i + 1 + p);
                                (i + 1, end, (end + 1).min(s.len()))
                            }
                            _ => {
                                let mut end = i;
                                while end < s.len()
                                    && !s[end].is_ascii_whitespace()
                                    && s[end] != b'>'
                                {
                                    end += 1;
                                }
                                (i, end, end)
                            }
                        };
                        value = decode_entities(&decode_text(&s[vstart..vend], self.encoding))
                            .into_owned();
                        i = next;
                    }
                    attrs.push((name, value));
                }
            }
        }
        self.pos = i;
        attrs
    }
}

impl<'a> Iterator for Tokenizer<'a> {
    type Item = Token<'a>;

    fn next(&mut self) -> Option<Token<'a>> {
        let s = self.src;
        loop {
            let start = self.pos;
            if start >= s.len() {
                return None;
            }
            if s[start] == b'<' {
                match s.get(start + 1) {
                    Some(b'!') if s[start..].starts_with(b"<!--") => {
                        self.pos = find_bytes(s, start + 4, b"-->").map_or(s.len(), |p| p + 3);
                        continue;
                    }
                    Some(b'!' | b'?') => {
                        self.skip_to_gt(start);
                        continue;
                    }
                    Some(b'/') => {
                        let name = self.read_name(start + 2);
                        self.skip_to_gt(self.pos);
                        return Some(Token::End(name));
                    }
                    Some(b) if b.is_ascii_alphabetic() => {
                        let name = self.read_name(start + 1);
                        let attrs = self.read_attrs();
                        return Some(Token::Start {
                            pos: start,
                            name,
                            attrs,
                        });
                    }
                    _ => {}
                }
            }
            let end = find_bytes(s, start + 1, b"<").unwrap_or(s.len());
            self.pos = end;
            return Some(Token::Text(start, &s[start..end]));
        }
    }
}

fn attr<'v>(attrs: &'v [(String, String)], name: &str) -> Option<&'v str> {
    attrs
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

fn parse_filepos(value: &str) -> Option<usize> {
    value.trim().parse().ok()
}

/// Resolves `recindex="00001"` (MOBI 6) or `src="kindle:embed:0001?mime=…"` (KF8) to an
/// absolute PalmDB record index. Both forms are 1-based relative to the first image record.
fn image_record(attrs: &[(String, String)], first_image: Option<usize>) -> Option<usize> {
    let n = if let Some(rec) = attr(attrs, "recindex") {
        rec.trim().parse::<usize>().ok()?
    } else {
        let src = attr(attrs, "src")
            .or_else(|| attr(attrs, "xlink:href"))
            .or_else(|| attr(attrs, "href"))?;
        let digits = src.strip_prefix("kindle:embed:")?;
        let digits = digits.split(['?', '#']).next()?;
        usize::from_str_radix(digits, 32).ok()?
    };
    first_image?.checked_add(n.checked_sub(1)?)
}

// ── Document builder ────────────────────────────────────────────────────────

fn is_block_tag(name: &str) -> bool {
    matches!(
        name,
        "p" | "div"
            | "blockquote"
            | "li"
            | "ul"
            | "ol"
            | "dl"
            | "dd"
            | "dt"
            | "table"
            | "tr"
            | "td"
            | "th"
            | "caption"
            | "pre"
            | "center"
            | "section"
            | "article"
            | "aside"
            | "header"
            | "footer"
            | "figure"
            | "figcaption"
            | "br"
            | "hr"
            | "body"
    )
}

fn heading_level(name: &str) -> Option<usize> {
    match name.as_bytes() {
        [b'h', d @ b'1'..=b'6'] => Some(usize::from(d - b'0')),
        _ => None,
    }
}

struct Link {
    source: usize,
    target: usize,
    text: String,
}

struct DocBuilder<'a> {
    book_id: &'a str,
    first_image: Option<usize>,
    is_image: &'a mut dyn FnMut(usize) -> bool,

    sentences: Vec<SentenceItem>,
    html_chapters: Vec<ChapterHtml>,
    /// `(first sentence id, has a real title)` for each pushed chapter.
    chapter_starts: Vec<(usize, bool)>,
    chap_html: String,
    chap_start_sid: usize,
    inferred_title: Option<String>,
    fallback_title: Option<String>,
    paragraph_idx: usize,

    block_text: String,
    block_pos: Option<usize>,
    heading: Option<usize>,
    in_head: bool,
    skip_until: Option<String>,

    /// `(filepos of the block's first text, first sentence id)` for each emitted block.
    block_starts: Vec<(usize, usize)>,
    headings: Vec<(String, usize, usize)>,
    links: Vec<Link>,
    open_link: Option<Link>,
    guide_toc: Option<usize>,
    pagebreaks: Vec<usize>,
}

impl<'a> DocBuilder<'a> {
    fn new(
        book_id: &'a str,
        first_image: Option<usize>,
        is_image: &'a mut dyn FnMut(usize) -> bool,
    ) -> Self {
        Self {
            book_id,
            first_image,
            is_image,
            sentences: Vec::new(),
            html_chapters: Vec::new(),
            chapter_starts: Vec::new(),
            chap_html: String::new(),
            chap_start_sid: 0,
            inferred_title: None,
            fallback_title: None,
            paragraph_idx: 0,
            block_text: String::new(),
            block_pos: None,
            heading: None,
            in_head: false,
            skip_until: None,
            block_starts: Vec::new(),
            headings: Vec::new(),
            links: Vec::new(),
            open_link: None,
            guide_toc: None,
            pagebreaks: Vec::new(),
        }
    }

    fn push_text(&mut self, pos: usize, text: &str) {
        if self.block_pos.is_none() && !text.trim().is_empty() {
            self.block_pos = Some(pos);
        }
        self.block_text.push_str(text);
        if let Some(link) = &mut self.open_link {
            link.text.push_str(text);
        }
    }

    fn flush(&mut self) {
        let raw = std::mem::take(&mut self.block_text);
        let pos = self.block_pos.take();
        let Some(pos) = pos else { return };
        let first_sid = self.sentences.len();
        let is_heading = self.heading.is_some();
        let tag = self
            .heading
            .map_or(Cow::Borrowed("p"), |l| Cow::Owned(format!("h{l}")));
        emit_epub_text_block(
            &tag,
            &raw,
            is_heading,
            self.html_chapters.len(),
            &mut self.inferred_title,
            &mut self.sentences,
            &mut self.chap_html,
            &mut self.paragraph_idx,
        );
        if self.sentences.len() == first_sid {
            return;
        }
        self.block_starts.push((pos, first_sid));
        let cleaned = raw.split_whitespace().collect::<Vec<_>>().join(" ");
        if let Some(level) = self.heading.filter(|&l| l <= 3) {
            self.headings.push((cleaned.clone(), first_sid, level));
        }
        if first_sid == self.chap_start_sid && cleaned.chars().count() <= MAX_FALLBACK_TITLE_CHARS {
            self.fallback_title = Some(cleaned);
        }
    }

    fn end_chapter(&mut self) {
        self.flush();
        if self.chap_html.trim().is_empty() {
            return;
        }
        let title = self
            .inferred_title
            .take()
            .or_else(|| self.fallback_title.take())
            .filter(|t| !t.trim().is_empty());
        let titled = title.is_some();
        let title = title.unwrap_or_else(|| format!("Section {}", self.html_chapters.len() + 1));
        self.html_chapters.push(ChapterHtml {
            title,
            html: std::mem::take(&mut self.chap_html),
        });
        self.chapter_starts.push((self.chap_start_sid, titled));
        self.chap_start_sid = self.sentences.len();
        self.fallback_title = None;
    }

    fn emit_image(&mut self, attrs: &[(String, String)]) {
        let Some(record) = image_record(attrs, self.first_image) else {
            return;
        };
        if !(self.is_image)(record) {
            return;
        }
        self.flush();
        let url = media_url("mobi", self.book_id, &record.to_string());
        let alt = attr(attrs, "alt")
            .filter(|a| !a.trim().is_empty())
            .unwrap_or("Book image");
        self.chap_html.push_str(&format!(
            r#"<figure class="br-figure"><img src="{}" alt="{}" loading="lazy" decoding="async"/></figure>"#,
            escape_html(&url),
            escape_html(alt)
        ));
        self.chap_html.push('\n');
    }

    fn handle(&mut self, token: Token<'_>, encoding: TextEncoding) {
        if let Some(until) = &self.skip_until {
            match &token {
                Token::End(name) if name == until => self.skip_until = None,
                // Keep SVG-wrapped illustrations (common for KF8 covers and plates).
                Token::Start { name, attrs, .. } if until == "svg" && name == "image" => {
                    self.emit_image(attrs);
                }
                _ => {}
            }
            return;
        }
        match token {
            Token::Text(pos, bytes) => {
                if !self.in_head {
                    let text = decode_text(bytes, encoding);
                    self.push_text(pos, &decode_entities(&text));
                }
            }
            Token::Start { pos, name, attrs } => match name.as_str() {
                "script" | "style" | "title" | "svg" => self.skip_until = Some(name),
                "head" => self.in_head = true,
                "reference" => {
                    if attr(&attrs, "type").is_some_and(|t| t.eq_ignore_ascii_case("toc")) {
                        self.guide_toc = attr(&attrs, "filepos").and_then(parse_filepos);
                    }
                }
                "html" => {
                    self.in_head = false;
                    self.end_chapter();
                }
                "mbp:pagebreak" => {
                    self.pagebreaks.push(pos);
                    self.end_chapter();
                }
                "img" => self.emit_image(&attrs),
                "a" => {
                    if let Some(target) = attr(&attrs, "filepos").and_then(parse_filepos) {
                        self.open_link = Some(Link {
                            source: pos,
                            target,
                            text: String::new(),
                        });
                    }
                }
                _ => {
                    if let Some(level) = heading_level(&name) {
                        self.flush();
                        self.heading = Some(level);
                    } else if is_block_tag(&name) {
                        if name == "body" {
                            self.in_head = false;
                        }
                        self.flush();
                    }
                }
            },
            Token::End(name) => match name.as_str() {
                "head" => self.in_head = false,
                "a" => {
                    if let Some(link) = self.open_link.take() {
                        self.links.push(link);
                    }
                }
                _ => {
                    if heading_level(&name).is_some() {
                        self.flush();
                        self.heading = None;
                    } else if is_block_tag(&name) {
                        self.flush();
                    }
                }
            },
        }
    }

    fn sentence_at_or_after(&self, filepos: usize) -> Option<usize> {
        let i = self.block_starts.partition_point(|&(p, _)| p < filepos);
        self.block_starts.get(i).map(|&(_, sid)| sid)
    }

    /// Guide TOC-page links (or, failing that, h1–h3 headings), merged with the titled
    /// page-break chapter starts they miss. Guide TOCs are often generated from a few headings
    /// and skip chapters whose titles are styled paragraphs.
    fn build_toc(&self) -> Vec<TocEntry> {
        let entry = |title: &str, sentence_idx, level| TocEntry {
            title: title.to_string(),
            sentence_idx,
            page: None,
            level,
        };
        let mut toc: Vec<TocEntry> = Vec::new();
        if let Some(toc_pos) = self.guide_toc {
            let toc_end = self
                .pagebreaks
                .iter()
                .copied()
                .find(|&p| p > toc_pos)
                .unwrap_or(usize::MAX);
            toc = self
                .links
                .iter()
                .filter(|l| l.source >= toc_pos && l.source < toc_end)
                .filter_map(|l| {
                    let title = l.text.split_whitespace().collect::<Vec<_>>().join(" ");
                    let sid = self.sentence_at_or_after(l.target)?;
                    (!title.is_empty()).then(|| entry(&title, sid, 1))
                })
                .collect();
        }
        if toc.is_empty()
            && let Some(min_level) = self.headings.iter().map(|h| h.2).min()
        {
            toc = self
                .headings
                .iter()
                .map(|(title, sid, level)| entry(title, *sid, level - min_level + 1))
                .collect();
        }

        let has_primary = !toc.is_empty();
        let mut covered: HashSet<usize> = toc.iter().map(|t| t.sentence_idx).collect();
        for (chapter, &(sid, titled)) in self.html_chapters.iter().zip(&self.chapter_starts) {
            if sid < self.sentences.len() && (titled || !has_primary) && covered.insert(sid) {
                toc.push(entry(&chapter.title, sid, 1));
            }
        }
        toc.sort_by_key(|t| t.sentence_idx);
        toc
    }
}

fn build_document(
    html: &[u8],
    encoding: TextEncoding,
    first_image: Option<usize>,
    mut book: BookMeta,
    is_image: &mut dyn FnMut(usize) -> bool,
) -> DocumentPayload {
    let book_id = book.id.clone();
    let mut builder = DocBuilder::new(&book_id, first_image, is_image);
    let tokens = Tokenizer {
        src: html,
        pos: 0,
        encoding,
    };
    for token in tokens {
        builder.handle(token, encoding);
    }
    builder.end_chapter();

    let toc = builder.build_toc();
    book.total_sentences = builder.sentences.len();
    book.total_words = builder
        .sentences
        .iter()
        .map(|s| s.text.split_whitespace().count())
        .sum();
    DocumentPayload {
        book,
        sentences: builder.sentences,
        toc,
        html_chapters: builder.html_chapters,
    }
}

// ── Public API ──────────────────────────────────────────────────────────────

fn open_book(path: &Path) -> Result<(BufReader<File>, PalmDb, MobiHeader), String> {
    let file = File::open(path).map_err(|e| format!("Failed opening MOBI: {e}"))?;
    let mut reader = BufReader::new(file);
    let db = PalmDb::read(&mut reader)?;
    let rec0 = db.read_record(&mut reader, 0)?;
    let header = parse_header(&db, &rec0)?;
    Ok((reader, db, header))
}

/// Parses a DRM-free MOBI/AZW/AZW3/PRC book into HTML chapters, sentences and a TOC.
pub fn parse_mobi(path: &Path, mut book: BookMeta) -> Result<DocumentPayload, String> {
    let (mut reader, db, header) = open_book(path)?;
    if book.title.trim().is_empty()
        && let Some(title) = &header.title
    {
        book.title = title.clone();
    }
    let raw = read_raw_text(&db, &mut reader, &header)?;
    if !header.is_html {
        return parse_txt_text(&decode_text(&raw, header.encoding), book);
    }

    let mut is_image = |record: usize| {
        db.read_record_prefix(&mut reader, record, 16)
            .is_ok_and(|head| detect_raster_ext(&head).is_some())
    };
    Ok(build_document(
        &raw,
        header.encoding,
        header.first_image,
        book,
        &mut is_image,
    ))
}

/// Reads an embedded raster image record, returning its bytes and file extension.
pub fn read_mobi_image(path: &Path, record: usize) -> Result<(Vec<u8>, &'static str), String> {
    let file = File::open(path).map_err(|e| format!("Failed opening MOBI: {e}"))?;
    let mut reader = BufReader::new(file);
    let db = PalmDb::read(&mut reader)?;
    let bytes = db.read_record(&mut reader, record)?;
    let ext = detect_raster_ext(&bytes).ok_or_else(|| "Record is not an image".to_string())?;
    Ok((bytes, ext))
}

/// Extracts the EXTH cover (or thumbnail) image of a MOBI book.
pub fn extract_mobi_cover(path: &Path) -> Option<(Vec<u8>, &'static str)> {
    let (_, _, header) = open_book(path).ok()?;
    [header.cover, header.thumbnail]
        .into_iter()
        .flatten()
        .find_map(|record| read_mobi_image(path, record).ok())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::models::BookFormat;

    fn book() -> BookMeta {
        BookMeta {
            id: "book-1".to_string(),
            format: BookFormat::Mobi,
            ..BookMeta::default()
        }
    }

    fn put32(buf: &mut [u8], off: usize, v: u32) {
        buf[off..off + 4].copy_from_slice(&v.to_be_bytes());
    }

    fn palmdb(kind: &[u8; 8], records: &[Vec<u8>]) -> Vec<u8> {
        let mut out = vec![0u8; PALMDB_HEADER_LEN];
        out[..9].copy_from_slice(b"palm-name");
        out[60..68].copy_from_slice(kind);
        out[76..78].copy_from_slice(&(records.len() as u16).to_be_bytes());
        let mut offset = PALMDB_HEADER_LEN + records.len() * 8 + 2;
        for (i, rec) in records.iter().enumerate() {
            out.extend_from_slice(&(offset as u32).to_be_bytes());
            out.extend_from_slice(&((2 * i) as u32).to_be_bytes());
            offset += rec.len();
        }
        out.extend_from_slice(&[0, 0]);
        for rec in records {
            out.extend_from_slice(rec);
        }
        out
    }

    struct Rec0 {
        compression: u16,
        text_len: usize,
        text_records: u16,
        encryption: u16,
        utf8: bool,
        first_image: u32,
        extra_flags: u16,
        exth: Vec<(u32, Vec<u8>)>,
    }

    fn record0(r: &Rec0) -> Vec<u8> {
        const HEADER_LEN: usize = 0xE8;
        let mut rec = vec![0u8; 16 + HEADER_LEN];
        rec[0..2].copy_from_slice(&r.compression.to_be_bytes());
        put32(&mut rec, 4, r.text_len as u32);
        rec[8..10].copy_from_slice(&r.text_records.to_be_bytes());
        rec[10..12].copy_from_slice(&4096u16.to_be_bytes());
        rec[12..14].copy_from_slice(&r.encryption.to_be_bytes());
        rec[16..20].copy_from_slice(b"MOBI");
        put32(&mut rec, 20, HEADER_LEN as u32);
        put32(&mut rec, 28, if r.utf8 { 65001 } else { 1252 });
        put32(&mut rec, 36, 6);
        put32(&mut rec, 0x6C, r.first_image);
        put32(&mut rec, 0x80, 0x40);
        put32(&mut rec, 0xC0, NO_INDEX);
        rec[0xF2..0xF4].copy_from_slice(&r.extra_flags.to_be_bytes());
        rec.extend_from_slice(b"EXTH");
        let exth_len: usize = 12 + r.exth.iter().map(|(_, d)| 8 + d.len()).sum::<usize>();
        rec.extend_from_slice(&(exth_len as u32).to_be_bytes());
        rec.extend_from_slice(&(r.exth.len() as u32).to_be_bytes());
        for (kind, data) in &r.exth {
            rec.extend_from_slice(&kind.to_be_bytes());
            rec.extend_from_slice(&((8 + data.len()) as u32).to_be_bytes());
            rec.extend_from_slice(data);
        }
        let name = b"Header Name";
        let name_off = rec.len();
        rec.extend_from_slice(name);
        put32(&mut rec, 0x54, name_off as u32);
        put32(&mut rec, 0x58, name.len() as u32);
        rec
    }

    /// Valid (non-optimal) PalmDOC encoding: plain bytes as-is, others via 1..=8 literal runs.
    fn palmdoc_compress(src: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for &b in src {
            if b == 0 || (0x09..=0x7F).contains(&b) {
                out.push(b);
            } else {
                out.extend_from_slice(&[1, b]);
            }
        }
        out
    }

    /// Writes `bytes` to a unique temp file that is removed when dropped.
    struct TempBook(std::path::PathBuf);

    impl Drop for TempBook {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn write_temp(bytes: &[u8]) -> (TempBook, std::path::PathBuf) {
        let path =
            std::env::temp_dir().join(format!("bookreader_mobi_{}.mobi", uuid::Uuid::new_v4()));
        std::fs::write(&path, bytes).unwrap();
        (TempBook(path.clone()), path)
    }

    pub(crate) const PNG: &[u8] = b"\x89PNG\r\n\x1a\nfake-image-data";

    #[test]
    fn palmdoc_decompresses_literals_runs_spaces_and_backrefs() {
        // "ab", space+'c', 2 raw bytes "xy", then back-reference distance 6 length 3 ("ab ").
        let src = [b'a', b'b', 0xE3, 0x02, b'x', b'y', 0x80, 0x30, 0x80, 0xF8];
        assert_eq!(palmdoc_decompress(&src), b"ab cxyab ");
    }

    #[test]
    fn trailing_entries_are_stripped_before_decompression() {
        let rec = [b"hello".as_slice(), &[0x00], &[0x11, 0x22, 0x83]].concat();
        assert_eq!(trailing_entries_size(&rec, 0b11), 4);
        assert_eq!(trailing_entries_size(&rec, 0b10), 3);
        assert_eq!(trailing_entries_size(&rec, 0), 0);
    }

    #[test]
    fn huff_cdic_decodes_terminal_and_nested_phrases() {
        // Every byte value is an 8-bit terminal code mapping to phrase 255 - byte.
        let mut huff = b"HUFF\0\0\0\x18".to_vec();
        huff.extend_from_slice(&24u32.to_be_bytes());
        huff.extend_from_slice(&(24u32 + 1024).to_be_bytes());
        huff.extend_from_slice(&[0u8; 8]);
        for _ in 0..256 {
            huff.extend_from_slice(&((255u32 << 8) | 0x80 | 8).to_be_bytes());
        }
        huff.extend_from_slice(&[0u8; 256]);

        let mut phrases: Vec<(Vec<u8>, bool)> =
            (0..256u32).map(|i| (vec![(255 - i) as u8], true)).collect();
        // Byte 'A' expands to a still-compressed phrase that decodes as "xy".
        phrases[255 - usize::from(b'A')] = (b"xy".to_vec(), false);
        let mut cdic = b"CDIC\0\0\0\x10".to_vec();
        cdic.extend_from_slice(&256u32.to_be_bytes());
        cdic.extend_from_slice(&8u32.to_be_bytes());
        let mut table = Vec::new();
        let mut body = Vec::new();
        for (bytes, done) in &phrases {
            table.extend_from_slice(&((512 + body.len()) as u16).to_be_bytes());
            let flag = if *done { 0x8000 } else { 0 };
            body.extend_from_slice(&(bytes.len() as u16 | flag).to_be_bytes());
            body.extend_from_slice(bytes);
        }
        cdic.extend_from_slice(&table);
        cdic.extend_from_slice(&body);

        let mut decoder = HuffDecoder::new(&huff, &[cdic]).unwrap();
        assert_eq!(decoder.unpack(b"Hi A!", 0).unwrap(), b"Hi xy!");
        assert_eq!(decoder.unpack(b"AA", 0).unwrap(), b"xyxy");
    }

    fn sample_html() -> Vec<u8> {
        let template = concat!(
            "<html><head><title>ignored</title><guide>",
            "<reference type=\"toc\" title=\"Contents\" filepos=0000000000 /></guide></head><body>",
            "<p>Contents</p><p><a filepos=0000000000>The Beginning</a></p>",
            "<p><a filepos=0000000000>The End</a></p><mbp:pagebreak/>",
            "<h2>Chapter One</h2><p>It was a dark night. Rain fell&nbsp;hard.</p>",
            "<p><img recindex=\"00001\" alt=\"Map\"/><img recindex=\"00002\"/></p><mbp:pagebreak/>",
            "<h2>Chapter Two</h2><p>Caf\u{e9} au lait &amp; \u{201c}more\u{201d}.</p></body></html>"
        );
        // Encode as CP1252 to exercise the codepage table.
        let mut html: Vec<u8> = template
            .chars()
            .map(|c| match c {
                '\u{e9}' => 0xE9,
                '\u{201c}' => 0x93,
                '\u{201d}' => 0x94,
                c => c as u8,
            })
            .collect();
        let find = |html: &[u8], needle: &[u8]| find_bytes(html, 0, needle).unwrap();
        let targets = [
            find(&html, b"<p>Contents"),
            find(&html, b"<h2>Chapter One"),
            find(&html, b"<h2>Chapter Two"),
        ];
        for target in targets {
            let slot = find(&html, b"0000000000");
            html[slot..slot + 10].copy_from_slice(format!("{target:010}").as_bytes());
        }
        html
    }

    /// A two-chapter CP1252 PalmDOC book with a guide TOC, EXTH title and a PNG cover (record 3).
    pub(crate) fn sample_mobi(encryption: u16) -> Vec<u8> {
        let html = sample_html();
        let (a, b) = html.split_at(html.len() / 2);
        // extra_flags bit 1: each text record ends with a one-byte trailing entry.
        let text_records: Vec<Vec<u8>> = [a, b]
            .iter()
            .map(|part| [palmdoc_compress(part), vec![0x81]].concat())
            .collect();
        let rec0 = record0(&Rec0 {
            compression: COMPRESSION_PALMDOC,
            text_len: html.len(),
            text_records: 2,
            encryption,
            utf8: false,
            first_image: 3,
            extra_flags: 0b10,
            exth: vec![
                (503, b"Real Title".to_vec()),
                (201, 0u32.to_be_bytes().to_vec()),
            ],
        });
        let mut records = vec![rec0];
        records.extend(text_records);
        records.push(PNG.to_vec());
        records.push(b"FLIS-not-an-image".to_vec());
        palmdb(b"BOOKMOBI", &records)
    }

    #[test]
    fn parses_palmdoc_mobi_with_guide_toc_chapters_and_images() {
        let (_dir, path) = write_temp(&sample_mobi(0));
        let doc = parse_mobi(&path, book()).unwrap();

        assert_eq!(doc.book.title, "Real Title");
        let texts: Vec<&str> = doc.sentences.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "Contents",
                "The Beginning",
                "The End",
                "Chapter One",
                "It was a dark night.",
                "Rain fell hard.",
                "Chapter Two",
                "Café au lait & “more”.",
            ]
        );
        assert_eq!(doc.book.total_sentences, texts.len());

        let toc: Vec<(&str, usize)> = doc
            .toc
            .iter()
            .map(|t| (t.title.as_str(), t.sentence_idx))
            .collect();
        // Guide links, plus the titled "Contents" page chapter that the guide doesn't list.
        assert_eq!(toc, [("Contents", 0), ("The Beginning", 3), ("The End", 6)]);

        let titles: Vec<&str> = doc.html_chapters.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(titles, ["Contents", "Chapter One", "Chapter Two"]);
        assert_eq!(doc.sentences[4].chapter_idx, Some(1));
        assert!(doc.sentences[3].is_section_break);
        let ch1 = &doc.html_chapters[1].html;
        assert!(ch1.contains("<h2><span class=\"br-sent\" data-sid=\"3\">Chapter One</span></h2>"));
        assert!(ch1.contains(&escape_html(&media_url("mobi", "book-1", "3"))));
        assert!(ch1.contains("alt=\"Map\""));
        // Record 4 is not a raster image, so it is not emitted.
        assert_eq!(ch1.matches("<figure").count(), 1);
        assert!(!doc.html_chapters[0].html.contains("ignored"));
    }

    #[test]
    fn serves_cover_and_image_records_only() {
        let (_dir, path) = write_temp(&sample_mobi(0));
        assert_eq!(extract_mobi_cover(&path), Some((PNG.to_vec(), "png")));
        assert_eq!(read_mobi_image(&path, 3).unwrap().1, "png");
        assert!(read_mobi_image(&path, 1).is_err());
        assert!(read_mobi_image(&path, 99).is_err());
    }

    #[test]
    fn rejects_drm_protected_and_non_mobi_files() {
        let (_dir, path) = write_temp(&sample_mobi(2));
        let err = parse_mobi(&path, book()).unwrap_err();
        assert!(err.contains("DRM"), "{err}");

        let (_dir2, junk) = write_temp(b"definitely not a palm database file at all......................................................");
        assert!(parse_mobi(&junk, book()).is_err());
    }

    #[test]
    fn kf8_style_book_uses_embed_images_and_heading_toc() {
        let html = concat!(
            "<html><head><style>p{}</style></head><body><h1>Part I</h1>",
            "<p>Intro text.</p><img src=\"kindle:embed:0002?mime=image/png\"/>",
            "<h2>Section A</h2><p>More text.</p>",
            "<svg><image xlink:href=\"kindle:embed:000A\"/><text>skip</text></svg></body></html>",
            "<html><head></head><body><h2>Section B</h2><p>Final text.</p></body></html>"
        );
        let mut seen = Vec::new();
        let mut is_image = |rec: usize| {
            seen.push(rec);
            true
        };
        let doc = build_document(
            html.as_bytes(),
            TextEncoding::Utf8,
            Some(10),
            book(),
            &mut is_image,
        );
        assert_eq!(seen, [11, 19]);
        let toc: Vec<(&str, usize, usize)> = doc
            .toc
            .iter()
            .map(|t| (t.title.as_str(), t.sentence_idx, t.level))
            .collect();
        assert_eq!(
            toc,
            [("Part I", 0, 1), ("Section A", 2, 2), ("Section B", 4, 2)]
        );
        assert_eq!(doc.html_chapters.len(), 2);
        assert_eq!(doc.html_chapters[1].title, "Section B");
    }

    #[test]
    fn plain_palmdoc_text_books_use_the_txt_parser() {
        let text = b"First paragraph here.\n\nSecond paragraph.";
        let mut rec0 = vec![0u8; 16];
        rec0[0..2].copy_from_slice(&COMPRESSION_NONE.to_be_bytes());
        put32(&mut rec0, 4, text.len() as u32);
        rec0[8..10].copy_from_slice(&1u16.to_be_bytes());
        let (_dir, path) = write_temp(&palmdb(b"TEXtREAd", &[rec0, text.to_vec()]));
        let doc = parse_mobi(&path, book()).unwrap();
        assert_eq!(doc.book.title, "palm-name");
        assert_eq!(doc.sentences.len(), 2);
    }
}
