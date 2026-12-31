// shard.ts の移植（形式 v1、バイト互換）
use crate::types::{FareSet, NodeMeta};
use std::collections::HashMap;

const FORMAT_VERSION: u16 = 1;
const NULL_U16: u16 = 0xffff;
const ORDINARY_INDEX: usize = 1;
const CLASS_COUNT: usize = 5;

#[derive(Clone, Debug)]
pub struct BreakdownRow {
    pub route_id: String,
    pub route_name: String,
    pub company_id: String,
    pub km: f64,
    pub fare_share: f64,
}

#[derive(Clone, Debug)]
pub enum ClassResult {
    Ok {
        source: &'static str,
        fares: FareSet,
        distance_km: Option<f64>,
        passed: Vec<(String, String)>, // (node_id, name)
        breakdown: Vec<BreakdownRow>,
    },
    Err {
        reason: String,
    },
}

pub struct PrecomputeMeta {
    pub data_version: String,
    pub strings: Vec<String>,
    pub string_index: HashMap<String, usize>,
    pub nodes: Vec<NodeMeta>,
    pub node_index: HashMap<String, usize>,
}

struct Writer {
    buf: Vec<u8>,
}
impl Writer {
    fn new() -> Writer {
        Writer { buf: Vec::new() }
    }
    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn f32(&mut self, v: f32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn bytes(&mut self, b: &[u8]) {
        self.buf.extend_from_slice(b);
    }
    fn ascii(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }
    fn str16(&mut self, s: &str) -> Result<(), String> {
        let b = s.as_bytes();
        if b.len() > 0xffff {
            return Err(format!(
                "shard: string too long for u16 length: {} bytes: {s}",
                b.len()
            ));
        }
        self.u16(b.len() as u16);
        self.bytes(b);
        Ok(())
    }
}

pub fn build_meta(
    data_version: &str,
    nodes: &[NodeMeta],
    extra_strings: &[String],
) -> Result<PrecomputeMeta, String> {
    let mut strings: Vec<String> = Vec::new();
    let mut string_index: HashMap<String, usize> = HashMap::new();
    let add_string = |s: &str, strings: &mut Vec<String>, index: &mut HashMap<String, usize>| {
        if !index.contains_key(s) {
            index.insert(s.to_string(), strings.len());
            strings.push(s.to_string());
        }
    };
    for n in nodes {
        add_string(&n.id, &mut strings, &mut string_index);
        add_string(&n.name, &mut strings, &mut string_index);
        add_string(&n.route, &mut strings, &mut string_index);
        add_string(&n.route_name, &mut strings, &mut string_index);
        add_string(&n.company, &mut strings, &mut string_index);
        add_string(&n.kind, &mut strings, &mut string_index);
    }
    for s in extra_strings {
        add_string(s, &mut strings, &mut string_index);
    }
    if strings.len() >= 65536 {
        return Err(format!(
            "shard: string table too large: {} entries (must be < 65536)",
            strings.len()
        ));
    }
    let mut node_index = HashMap::new();
    for (i, n) in nodes.iter().enumerate() {
        node_index.entry(n.id.clone()).or_insert(i);
    }
    Ok(PrecomputeMeta {
        data_version: data_version.to_string(),
        strings,
        string_index,
        nodes: nodes.to_vec(),
        node_index,
    })
}

fn string_idx(meta: &PrecomputeMeta, s: &str) -> Result<u16, String> {
    meta.string_index
        .get(s)
        .map(|&i| i as u16)
        .ok_or_else(|| format!("shard: string not in string table: {s:?}"))
}

pub fn encode_meta(meta: &PrecomputeMeta) -> Result<Vec<u8>, String> {
    if meta.strings.len() >= 65536 {
        return Err(format!(
            "shard: string table too large: {} entries (must be < 65536)",
            meta.strings.len()
        ));
    }
    let mut w = Writer::new();
    w.ascii("RSPM");
    w.u16(FORMAT_VERSION);
    w.str16(&meta.data_version)?;
    w.u32(meta.strings.len() as u32);
    for s in &meta.strings {
        w.str16(s)?;
    }
    w.u32(meta.nodes.len() as u32);
    for n in &meta.nodes {
        w.u16(string_idx(meta, &n.id)?);
        w.u16(string_idx(meta, &n.name)?);
        w.u16(string_idx(meta, &n.route)?);
        w.u16(string_idx(meta, &n.route_name)?);
        w.u16(string_idx(meta, &n.company)?);
        w.u16(string_idx(meta, &n.kind)?);
        w.f32(n.lat.map(|v| v as f32).unwrap_or(f32::NAN));
        w.f32(n.lon.map(|v| v as f32).unwrap_or(f32::NAN));
    }
    Ok(w.buf)
}

fn encode_fare(v: Option<f64>, what: &str) -> Result<u16, String> {
    match v {
        None => Ok(NULL_U16),
        Some(v) => {
            if v != v.trunc() || v % 10.0 != 0.0 || v / 10.0 < 0.0 || v / 10.0 >= NULL_U16 as f64
            {
                return Err(format!(
                    "shard: {what} must be a multiple of 10 with 0 <= v/10 < 0xFFFF, got {v}"
                ));
            }
            Ok((v / 10.0) as u16)
        }
    }
}

fn encode_km(v: Option<f64>, what: &str) -> Result<u16, String> {
    match v {
        None => Ok(NULL_U16),
        Some(v) => {
            let scaled = crate::types::js_round(v * 10.0);
            if !v.is_finite()
                || (v * 10.0 - scaled).abs() >= 1e-6
                || scaled < 0.0
                || scaled >= NULL_U16 as f64
            {
                return Err(format!(
                    "shard: {what} must be representable in 0.1km units with 0 <= v*10 < 0xFFFF, got {v}"
                ));
            }
            Ok(scaled as u16)
        }
    }
}

fn write_reason(
    w: &mut Writer,
    meta: &PrecomputeMeta,
    reason: &str,
    from_id: &str,
    to_id: &str,
) -> Result<(), String> {
    let unknown_id = if meta.node_index.contains_key(from_id) {
        to_id
    } else {
        from_id
    };
    let code: u8 = match reason {
        "no_route_in_graph" => 0,
        "no_data" => 1,
        "etc_only_endpoint" => 2,
        _ => {
            if reason == format!("entry_not_allowed: {from_id}") {
                3
            } else if reason == format!("exit_not_allowed: {to_id}") {
                4
            } else if reason == format!("entry_direction_not_allowed: {from_id}") {
                5
            } else if reason == format!("exit_direction_not_allowed: {to_id}") {
                6
            } else if reason == format!("unknown_node: {unknown_id}") {
                7
            } else {
                255
            }
        }
    };
    w.u8(code);
    if code == 255 {
        let b = reason.as_bytes();
        if b.len() > 0xff {
            return Err(format!(
                "shard: reason too long for u8 length: {} bytes: {reason:?}",
                b.len()
            ));
        }
        w.u8(b.len() as u8);
        w.bytes(b);
    }
    Ok(())
}

fn same_route(a: &ClassResult, b: &ClassResult) -> bool {
    let (a_passed, a_bd) = match a {
        ClassResult::Ok {
            passed, breakdown, ..
        } => (passed, breakdown),
        _ => return false,
    };
    let (b_passed, b_bd) = match b {
        ClassResult::Ok {
            passed, breakdown, ..
        } => (passed, breakdown),
        _ => return false,
    };
    if a_passed.len() != b_passed.len() {
        return false;
    }
    for i in 0..a_passed.len() {
        if a_passed[i].0 != b_passed[i].0 {
            return false;
        }
    }
    if a_bd.len() != b_bd.len() {
        return false;
    }
    for i in 0..a_bd.len() {
        let (x, y) = (&a_bd[i], &b_bd[i]);
        if x.route_id != y.route_id
            || x.route_name != y.route_name
            || x.company_id != y.company_id
            || x.km != y.km
            || x.fare_share != y.fare_share
        {
            return false;
        }
    }
    true
}

fn write_class_result(
    w: &mut Writer,
    meta: &PrecomputeMeta,
    result: &ClassResult,
    ordinary: &ClassResult,
    class_index: usize,
    from_id: &str,
    to_id: &str,
) -> Result<(), String> {
    let (source, fares, distance_km, passed, breakdown) = match result {
        ClassResult::Err { reason } => {
            w.u8(0);
            return write_reason(w, meta, reason, from_id, to_id);
        }
        ClassResult::Ok {
            source,
            fares,
            distance_km,
            passed,
            breakdown,
        } => (*source, *fares, *distance_km, passed, breakdown),
    };
    w.u8(1);
    w.u8(match source {
        "published" => 0,
        "flat" => 1,
        _ => 2,
    });
    w.u16(encode_fare(fares.normal, "fares.normal")?);
    w.u16(encode_fare(fares.etc, "fares.etc")?);
    w.u16(encode_fare(fares.midnight, "fares.midnight")?);
    w.u16(encode_fare(fares.holiday, "fares.holiday")?);
    w.u16(encode_km(distance_km, "distance_km")?);

    let shared = class_index != ORDINARY_INDEX
        && matches!(ordinary, ClassResult::Ok { .. })
        && same_route(result, ordinary);
    if shared {
        w.u8(0);
        return Ok(());
    }
    w.u8(1);
    if passed.len() > 0xffff {
        return Err(format!(
            "shard: passed too long: {} nodes (must be <= 0xFFFF)",
            passed.len()
        ));
    }
    w.u16(passed.len() as u16);
    for (node_id, _) in passed {
        let idx = meta.node_index.get(node_id).ok_or_else(|| {
            format!("shard: passed node id not in node table: {node_id:?}")
        })?;
        w.u16(*idx as u16);
    }
    if breakdown.len() > 0xff {
        return Err(format!(
            "shard: breakdown too long: {} rows (must be <= 0xFF)",
            breakdown.len()
        ));
    }
    w.u8(breakdown.len() as u8);
    for row in breakdown {
        w.u16(string_idx(meta, &row.route_id)?);
        w.u16(string_idx(meta, &row.route_name)?);
        w.u16(string_idx(meta, &row.company_id)?);
        w.u16(encode_km(Some(row.km), "breakdown.km")?);
        w.u16(encode_fare(Some(row.fare_share), "breakdown.fare_share")?);
    }
    Ok(())
}

// 通常シャード（全宛先）のエンコード。本体は encode_shard_range で、
// こちらは形式の基準としてテストと将来の呼び出し用に残す。
#[allow(dead_code)]
pub fn encode_shard(
    meta: &PrecomputeMeta,
    origin_index: usize,
    results: &[Vec<ClassResult>],
) -> Result<Vec<u8>, String> {
    encode_shard_range(meta, origin_index, 0, results)
}

/// 宛先レンジ [dest_start, dest_start + results.len()) の部分シャード。
/// 形式は通常シャードと同一（ヘッダの destCount はレンジ長）で、
/// レコードは宛先ごとに独立なため、レンジを隙間なく並べれば
/// `merge_shard_parts` で通常シャードにバイト一致で戻せる。
/// レンジ開始位置自体は形式に含まれないので、manifest 側
/// （destStart/destEnd）に必ず記録すること。
pub fn encode_shard_range(
    meta: &PrecomputeMeta,
    origin_index: usize,
    dest_start: usize,
    results: &[Vec<ClassResult>],
) -> Result<Vec<u8>, String> {
    let origin = meta.nodes.get(origin_index).ok_or_else(|| {
        format!(
            "shard: originIndex out of range: {origin_index} (node count {})",
            meta.nodes.len()
        )
    })?;
    if dest_start + results.len() > meta.nodes.len() {
        return Err(format!(
            "shard: dest range {}..{} exceeds node count {}",
            dest_start,
            dest_start + results.len(),
            meta.nodes.len()
        ));
    }
    let from_id = origin.id.clone();
    let mut record_bytes: Vec<Vec<u8>> = Vec::with_capacity(results.len());
    for (i, classes) in results.iter().enumerate() {
        let dest_index = dest_start + i;
        if classes.len() != CLASS_COUNT {
            return Err(format!(
                "shard: results[{dest_index}] must have {CLASS_COUNT} class results, got {}",
                classes.len()
            ));
        }
        let to_id = meta.nodes[dest_index].id.clone();
        let mut w = Writer::new();
        for class_index in 0..CLASS_COUNT {
            write_class_result(
                &mut w,
                meta,
                &classes[class_index],
                &classes[ORDINARY_INDEX],
                class_index,
                &from_id,
                &to_id,
            )?;
        }
        record_bytes.push(w.buf);
    }
    let mut header = Writer::new();
    header.ascii("RSPS");
    header.u16(FORMAT_VERSION);
    header.u32(origin_index as u32);
    header.u32(results.len() as u32);
    header.str16(&meta.data_version)?;
    let header_bytes = header.buf.len() + results.len() * 4;

    let mut w = Writer::new();
    w.bytes(&header.buf);
    let mut offset = header_bytes;
    for rec in &record_bytes {
        w.u32(offset as u32);
        offset += rec.len();
    }
    for rec in &record_bytes {
        w.bytes(rec);
    }
    Ok(w.buf)
}

/// validateEncodable（common.mjs）相当。問題があれば説明文字列。
pub fn validate_encodable(
    cr: &ClassResult,
    string_set: &std::collections::HashSet<String>,
    node_id_set: &std::collections::HashSet<String>,
) -> Option<String> {
    let (fares, distance_km, passed, breakdown) = match cr {
        ClassResult::Err { .. } => return None,
        ClassResult::Ok {
            fares,
            distance_km,
            passed,
            breakdown,
            ..
        } => (*fares, *distance_km, passed, breakdown),
    };
    for (slot, v) in [
        ("normal", fares.normal),
        ("etc", fares.etc),
        ("midnight", fares.midnight),
        ("holiday", fares.holiday),
    ] {
        if let Some(v) = v {
            if v != v.trunc() || v % 10.0 != 0.0 || v < 0.0 || v / 10.0 >= 0xffff as f64 {
                return Some(format!("fares.{slot}={v} が10円単位u16に収まらない"));
            }
        }
    }
    let km_bad = |v: Option<f64>| -> bool {
        match v {
            None => false,
            Some(v) => {
                !v.is_finite()
                    || (v * 10.0 - crate::types::js_round(v * 10.0)).abs() >= 1e-6
                    || v < 0.0
                    || crate::types::js_round(v * 10.0) >= 0xffff as f64
            }
        }
    };
    if km_bad(distance_km) {
        return Some(format!(
            "distance_km={} が0.1km単位u16に収まらない",
            distance_km.unwrap()
        ));
    }
    for (node_id, _) in passed {
        if !node_id_set.contains(node_id) {
            return Some(format!("passed のノードが M:nodes に無い: {node_id}"));
        }
    }
    for row in breakdown {
        for (field, val) in [
            ("route_id", &row.route_id),
            ("route_name", &row.route_name),
            ("company_id", &row.company_id),
        ] {
            if !string_set.contains(val) {
                return Some(format!("breakdown.{field} が文字列表に無い: {val}"));
            }
        }
        if km_bad(Some(row.km)) {
            return Some(format!("breakdown.km={} が不正", row.km));
        }
        if row.fare_share != row.fare_share.trunc() || row.fare_share % 10.0 != 0.0 {
            return Some(format!(
                "breakdown.fare_share={} が10円単位でない",
                row.fare_share
            ));
        }
    }
    None
}

/// シャード（通常・部分共通）のヘッダとレコード列。
pub struct ParsedShard<'a> {
    pub origin_index: usize,
    pub data_version: String,
    /// 宛先ごとのレコードバイト列（オフセット表の順）。
    pub records: Vec<&'a [u8]>,
}

fn read_u16(b: &[u8], pos: usize) -> Result<u16, String> {
    b.get(pos..pos + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
        .ok_or_else(|| "shard: truncated (u16)".to_string())
}

fn read_u32(b: &[u8], pos: usize) -> Result<u32, String> {
    b.get(pos..pos + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or_else(|| "shard: truncated (u32)".to_string())
}

/// シャードを検証しつつ分解する。オフセット表が単調で、レコード列が
/// ファイル末尾まで隙間なく並んでいることを要求する（統合で
/// バイト一致を保証するための前提）。
pub fn parse_shard(bytes: &[u8]) -> Result<ParsedShard<'_>, String> {
    if bytes.len() < 4 + 2 + 4 + 4 + 2 || &bytes[0..4] != b"RSPS" {
        return Err("shard: bad magic (RSPS でない)".to_string());
    }
    let version = read_u16(bytes, 4)?;
    if version != FORMAT_VERSION {
        return Err(format!("shard: unsupported format version {version}"));
    }
    let origin_index = read_u32(bytes, 6)? as usize;
    let dest_count = read_u32(bytes, 10)? as usize;
    let dv_len = read_u16(bytes, 14)? as usize;
    let dv_end = 16 + dv_len;
    let data_version = bytes
        .get(16..dv_end)
        .ok_or_else(|| "shard: truncated (data_version)".to_string())
        .and_then(|s| {
            std::str::from_utf8(s)
                .map(|v| v.to_string())
                .map_err(|_| "shard: data_version が UTF-8 でない".to_string())
        })?;
    let table_start = dv_end;
    let records_start = table_start + dest_count * 4;
    if records_start > bytes.len() {
        return Err("shard: truncated (offset table)".to_string());
    }
    let mut offsets: Vec<usize> = Vec::with_capacity(dest_count);
    for i in 0..dest_count {
        offsets.push(read_u32(bytes, table_start + i * 4)? as usize);
    }
    if dest_count > 0 && offsets[0] != records_start {
        return Err(format!(
            "shard: first offset {} != records start {records_start}",
            offsets[0]
        ));
    }
    let mut records: Vec<&[u8]> = Vec::with_capacity(dest_count);
    for i in 0..dest_count {
        let start = offsets[i];
        let end = if i + 1 < dest_count {
            offsets[i + 1]
        } else {
            bytes.len()
        };
        if start > end || end > bytes.len() {
            return Err(format!(
                "shard: record {i} offset range {start}..{end} が不正 (len {})",
                bytes.len()
            ));
        }
        records.push(&bytes[start..end]);
    }
    Ok(ParsedShard {
        origin_index,
        data_version,
        records,
    })
}

/// 部分シャード群（dest_start, bytes）を通常シャードへ統合する。
/// 全パートが同一起点・同一 data_version で、レンジが 0 から
/// expected_total まで隙間・重なりなく覆うことを要求する。
/// レコードは宛先独立でオフセット表は決定的なため、結果は
/// 分割せず計算したシャードとバイト一致する。
pub fn merge_shard_parts(
    parts: &[(usize, &[u8])],
    expected_total: usize,
) -> Result<Vec<u8>, String> {
    if parts.is_empty() {
        return Err("merge: パートが無い".to_string());
    }
    let mut sorted: Vec<(usize, ParsedShard)> = Vec::with_capacity(parts.len());
    for (dest_start, bytes) in parts {
        sorted.push((*dest_start, parse_shard(bytes)?));
    }
    sorted.sort_by_key(|(dest_start, _)| *dest_start);
    let origin_index = sorted[0].1.origin_index;
    let data_version = sorted[0].1.data_version.clone();
    let mut expect_start = 0usize;
    let mut record_bytes: Vec<&[u8]> = Vec::with_capacity(expected_total);
    for (dest_start, part) in &sorted {
        if part.origin_index != origin_index {
            return Err(format!(
                "merge: 起点が混在している ({} と {})",
                origin_index, part.origin_index
            ));
        }
        if part.data_version != data_version {
            return Err(format!(
                "merge: data_version が混在している ({data_version} と {})",
                part.data_version
            ));
        }
        if *dest_start != expect_start {
            return Err(format!(
                "merge: レンジに隙間/重なりがある (期待 destStart={expect_start}, 実際 {dest_start})"
            ));
        }
        expect_start += part.records.len();
        record_bytes.extend(part.records.iter().copied());
    }
    if expect_start != expected_total {
        return Err(format!(
            "merge: 宛先総数が一致しない ({expect_start} != 期待 {expected_total})"
        ));
    }
    let mut header = Writer::new();
    header.ascii("RSPS");
    header.u16(FORMAT_VERSION);
    header.u32(origin_index as u32);
    header.u32(expected_total as u32);
    header.str16(&data_version)?;
    let header_bytes = header.buf.len() + expected_total * 4;
    let mut w = Writer::new();
    w.bytes(&header.buf);
    let mut offset = header_bytes;
    for rec in &record_bytes {
        w.u32(offset as u32);
        offset += rec.len();
    }
    for rec in &record_bytes {
        w.bytes(rec);
    }
    Ok(w.buf)
}

/// meta.bin から (data_version, ノード数) を読む（統合時の宛先総数確認用）。
pub fn parse_meta_header(bytes: &[u8]) -> Result<(String, usize), String> {
    if bytes.len() < 4 + 2 + 2 || &bytes[0..4] != b"RSPM" {
        return Err("meta: bad magic (RSPM でない)".to_string());
    }
    let version = read_u16(bytes, 4)?;
    if version != FORMAT_VERSION {
        return Err(format!("meta: unsupported format version {version}"));
    }
    let mut pos = 6usize;
    let dv_len = read_u16(bytes, pos)? as usize;
    pos += 2;
    let data_version = bytes
        .get(pos..pos + dv_len)
        .ok_or_else(|| "meta: truncated (data_version)".to_string())
        .and_then(|s| {
            std::str::from_utf8(s)
                .map(|v| v.to_string())
                .map_err(|_| "meta: data_version が UTF-8 でない".to_string())
        })?;
    pos += dv_len;
    let string_count = read_u32(bytes, pos)? as usize;
    pos += 4;
    for _ in 0..string_count {
        let len = read_u16(bytes, pos)? as usize;
        pos += 2 + len;
        if pos > bytes.len() {
            return Err("meta: truncated (string table)".to_string());
        }
    }
    let node_count = read_u32(bytes, pos)? as usize;
    Ok((data_version, node_count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::FareSet;

    fn test_meta(n: usize) -> PrecomputeMeta {
        let nodes: Vec<NodeMeta> = (0..n)
            .map(|i| NodeMeta {
                id: format!("N{i:02}"),
                name: format!("node{i}"),
                route: "R".to_string(),
                route_name: "route".to_string(),
                company: "C".to_string(),
                kind: "ic".to_string(),
                lat: None,
                lon: None,
                entry: None,
                exit: None,
                entry_dir: None,
                exit_dir: None,
                entry_etc_dir: None,
                exit_etc_dir: None,
                ord_group: None,
                ord: None,
                access: None,
                blocked_to: Vec::new(),
                blocked_from: Vec::new(),
                entry_blocked_hops: Vec::new(),
                exit_blocked_hops: Vec::new(),
            })
            .collect();
        build_meta("test-v1", &nodes, &[]).unwrap()
    }

    fn ok_result(dest: usize) -> ClassResult {
        ClassResult::Ok {
            source: "computed",
            fares: FareSet {
                normal: Some((dest as f64 + 1.0) * 100.0),
                etc: Some((dest as f64 + 1.0) * 90.0),
                midnight: None,
                holiday: None,
            },
            distance_km: Some(dest as f64 + 0.5),
            passed: vec![(format!("N{dest:02}"), format!("node{dest}"))],
            breakdown: vec![BreakdownRow {
                route_id: "R".to_string(),
                route_name: "route".to_string(),
                company_id: "C".to_string(),
                km: dest as f64 + 0.5,
                fare_share: (dest as f64 + 1.0) * 100.0,
            }],
        }
    }

    fn results(n: usize) -> Vec<Vec<ClassResult>> {
        (0..n)
            .map(|d| {
                if d % 3 == 2 {
                    vec![
                        ClassResult::Err {
                            reason: format!("exit_not_allowed: N{d:02}"),
                        };
                        CLASS_COUNT
                    ]
                } else {
                    vec![ok_result(d); CLASS_COUNT]
                }
            })
            .collect()
    }

    #[test]
    fn split_merge_is_byte_identical() {
        let meta = test_meta(10);
        let all = results(10);
        let full = encode_shard(&meta, 0, &all).unwrap();
        // 3分割（不均等レンジ、順序もシャッフルして渡す）
        let p1 = encode_shard_range(&meta, 0, 0, &all[0..4]).unwrap();
        let p2 = encode_shard_range(&meta, 0, 4, &all[4..7]).unwrap();
        let p3 = encode_shard_range(&meta, 0, 7, &all[7..10]).unwrap();
        let merged = merge_shard_parts(&[(7, &p3), (0, &p1), (4, &p2)], 10).unwrap();
        assert_eq!(merged, full, "統合結果が通常シャードとバイト一致しない");
        // 単一パート（全宛先）もそのまま通る
        let merged1 = merge_shard_parts(&[(0, &full)], 10).unwrap();
        assert_eq!(merged1, full);
    }

    #[test]
    fn merge_rejects_gap_overlap_and_short_total() {
        let meta = test_meta(10);
        let all = results(10);
        let p1 = encode_shard_range(&meta, 0, 0, &all[0..4]).unwrap();
        let p3 = encode_shard_range(&meta, 0, 7, &all[7..10]).unwrap();
        assert!(merge_shard_parts(&[(0, &p1), (7, &p3)], 10).is_err(), "隙間");
        let p2 = encode_shard_range(&meta, 0, 4, &all[4..10]).unwrap();
        assert!(
            merge_shard_parts(&[(0, &p1), (4, &p2)], 9).is_err(),
            "総数不一致"
        );
        let overlap = encode_shard_range(&meta, 0, 3, &all[3..10]).unwrap();
        assert!(
            merge_shard_parts(&[(0, &p1), (3, &overlap)], 10).is_err(),
            "重なり"
        );
        // 別起点の混入
        let other = encode_shard_range(&meta, 1, 4, &all[4..10]).unwrap();
        assert!(merge_shard_parts(&[(0, &p1), (4, &other)], 10).is_err());
    }

    #[test]
    fn parse_meta_header_roundtrip() {
        let meta = test_meta(7);
        let bytes = encode_meta(&meta).unwrap();
        let (dv, nodes) = parse_meta_header(&bytes).unwrap();
        assert_eq!(dv, "test-v1");
        assert_eq!(nodes, 7);
    }
}
