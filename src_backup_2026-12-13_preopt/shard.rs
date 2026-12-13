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

pub fn encode_shard(
    meta: &PrecomputeMeta,
    origin_index: usize,
    results: &[Vec<ClassResult>],
) -> Result<Vec<u8>, String> {
    let origin = meta.nodes.get(origin_index).ok_or_else(|| {
        format!(
            "shard: originIndex out of range: {origin_index} (node count {})",
            meta.nodes.len()
        )
    })?;
    if results.len() > meta.nodes.len() {
        return Err(format!(
            "shard: destCount {} exceeds node count {}",
            results.len(),
            meta.nodes.len()
        ));
    }
    let from_id = origin.id.clone();
    let mut record_bytes: Vec<Vec<u8>> = Vec::with_capacity(results.len());
    for (dest_index, classes) in results.iter().enumerate() {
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
