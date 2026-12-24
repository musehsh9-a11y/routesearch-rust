// fixed.ts の移植（定額分割・名港トリトン・広島岩国道路）
use crate::engine::{
    base_fare, holiday_fare, midnight_fare_capped, rate, round10, taper, TAX, TERMINAL,
};
use crate::types::{js_num_str, js_round, RateClass, Segment, Step, VehicleClass};
use std::collections::HashMap;
use std::sync::OnceLock;

type FixedTable = HashMap<(String, String), [Option<f64>; 5]>;

fn table_of(pairs: &[(&str, &str, [f64; 5])]) -> FixedTable {
    let mut t = FixedTable::new();
    for (a, b, v) in pairs {
        t.insert(
            (a.to_string(), b.to_string()),
            [Some(v[0]), Some(v[1]), Some(v[2]), Some(v[3]), Some(v[4])],
        );
    }
    t
}

fn fixed_tsuda() -> &'static FixedTable {
    static T: OnceLock<FixedTable> = OnceLock::new();
    T.get_or_init(|| {
        table_of(&[
            ("津田東", "津田寒川", [142.858, 190.477, 190.477, 285.715, 476.191]),
            ("津田東", "志度", [238.096, 285.715, 333.334, 476.191, 809.524]),
            ("津田東", "さぬき三木", [380.953, 428.572, 523.81, 714.286, 1238.096]),
            ("津田東", "高松東", [428.572, 523.81, 619.048, 857.143, 1428.572]),
            ("津田寒川", "志度", [95.239, 142.858, 142.858, 190.477, 333.334]),
            ("津田寒川", "さぬき三木", [238.096, 285.715, 333.334, 428.572, 761.905]),
            ("津田寒川", "高松東", [285.715, 333.334, 428.572, 571.429, 952.381]),
            ("志度", "さぬき三木", [142.858, 142.858, 190.477, 238.096, 428.572]),
            ("志度", "高松東", [190.477, 238.096, 285.715, 380.953, 666.667]),
        ])
    })
}

fn fixed_imabari() -> &'static FixedTable {
    static T: OnceLock<FixedTable> = OnceLock::new();
    T.get_or_init(|| {
        table_of(&[
            ("今治湯ノ浦", "東予丹原", [190.477, 285.715, 333.334, 428.572, 714.286]),
            ("今治湯ノ浦", "いよ小松北", [285.715, 333.334, 428.572, 571.429, 952.381]),
            ("今治湯ノ浦", "いよ小松", [285.715, 380.953, 476.191, 619.048, 1047.62]),
            ("東予丹原", "いよ小松北", [95.239, 95.239, 95.239, 142.858, 238.096]),
            ("東予丹原", "いよ小松", [95.239, 95.239, 142.858, 190.477, 333.334]),
        ])
    })
}

fn fx_pre(table: &FixedTable, fa: &str, fb: &str, vc: VehicleClass) -> Option<f64> {
    if fa == fb {
        return Some(0.0);
    }
    let v = table
        .get(&(fa.to_string(), fb.to_string()))
        .or_else(|| table.get(&(fb.to_string(), fa.to_string())))?;
    v[vc.idx()]
}

fn fx_inc(table: &FixedTable, fa: &str, fb: &str, vc: VehicleClass) -> Option<f64> {
    fx_pre(table, fa, fb, vc).map(|p| round10(p * TAX))
}

// 名港トリトン
fn triton_coord(fac: &str) -> Option<f64> {
    match fac {
        "東海" => Some(0.0),
        "名港潮見" => Some(1.7),
        "名港中央" => Some(4.1),
        "飛島" => Some(6.1),
        _ => None,
    }
}

fn triton_fac_at(coord_str: &str) -> Option<&'static str> {
    // TS: Object.entries(TRITON_COORD) の [String(v), k]。値は 0/1.7/4.1/6.1
    match coord_str {
        "0" => Some("東海"),
        "1.7" => Some("名港潮見"),
        "4.1" => Some("名港中央"),
        "6.1" => Some("飛島"),
        _ => None,
    }
}

fn fixed_triton() -> &'static FixedTable {
    static T: OnceLock<FixedTable> = OnceLock::new();
    T.get_or_init(|| {
        table_of(&[
            ("名港中央", "飛島", [238.096, 285.715, 333.334, 428.572, 714.286]),
            ("名港潮見", "名港中央", [238.096, 333.334, 380.953, 523.81, 904.762]),
            ("名港潮見", "飛島", [476.191, 571.429, 714.286, 952.381, 1619.048]),
            ("東海", "名港中央", [428.572, 523.81, 666.667, 904.762, 1523.81]),
            ("東海", "名港潮見", [190.477, 238.096, 285.715, 380.953, 619.048]),
            ("東海", "飛島", [666.667, 809.524, 952.381, 1333.334, 2238.096]),
        ])
    })
}

const TRITON_DISC: [f64; 5] = [100.0, 150.0, 150.0, 250.0, 350.0];

pub struct TritonSplit {
    pub rest: Vec<Segment>,
    pub entry: String,
    pub exit: String,
}

pub fn triton_split(steps: &[Step]) -> Option<TritonSplit> {
    let mut lo: Option<f64> = None;
    let mut hi: Option<f64> = None;
    let mut rest: Vec<Segment> = Vec::new();
    for s in steps {
        let coords = if &*s.route == "ISEWANGAN" {
            match (triton_coord(&s.from_fac), triton_coord(&s.to_fac)) {
                (Some(a), Some(b)) => Some((a, b)),
                _ => None,
            }
        } else {
            None
        };
        if let Some((a, b)) = coords {
            lo = Some(match lo {
                None => a.min(b),
                Some(x) => x.min(a).min(b),
            });
            hi = Some(match hi {
                None => a.max(b),
                Some(x) => x.max(a).max(b),
            });
        } else {
            rest.push(Segment {
                km: s.km,
                cls: s.cls,
                route: Some(s.route.clone()),
            });
        }
    }
    let (lo, hi) = match (lo, hi) {
        (Some(lo), Some(hi)) if hi - lo > 1e-9 => (lo, hi),
        _ => return None,
    };
    let entry = triton_fac_at(&js_num_str(js_round(lo * 10.0) / 10.0))?;
    let exit = triton_fac_at(&js_num_str(js_round(hi * 10.0) / 10.0))?;
    Some(TritonSplit {
        rest,
        entry: entry.to_string(),
        exit: exit.to_string(),
    })
}

pub fn overlaps_triton(steps: &[Step]) -> bool {
    triton_split(steps).is_some()
}

struct TritonCalc {
    fx: f64,
    disc: f64,
    has_rest: bool,
    rest: Vec<Segment>,
}

fn triton_calc(steps: &[Step], vc: VehicleClass) -> Option<TritonCalc> {
    let sp = triton_split(steps)?;
    let f = fx_pre(fixed_triton(), &sp.entry, &sp.exit, vc)?;
    let fx = round10(f * TAX);
    let has_rest = sp.rest.iter().map(|s| s.km).sum::<f64>() > 1e-9;
    let is_full_span = (sp.entry == "東海" && sp.exit == "飛島")
        || (sp.entry == "飛島" && sp.exit == "東海");
    let disc = if has_rest && is_full_span {
        TRITON_DISC[vc.idx()]
    } else {
        0.0
    };
    Some(TritonCalc {
        fx,
        disc,
        has_rest,
        rest: sp.rest,
    })
}

pub fn triton_normal(steps: &[Step], vc: VehicleClass, etc: bool) -> Option<f64> {
    let c = triton_calc(steps, vc)?;
    let rest_normal = if c.has_rest {
        base_fare(&c.rest, vc, etc, TERMINAL)
    } else {
        0.0
    };
    Some(rest_normal + c.fx - c.disc)
}

pub fn triton_midnight(steps: &[Step], vc: VehicleClass) -> Option<f64> {
    let c = triton_calc(steps, vc)?;
    let base_disc = if c.has_rest {
        midnight_fare_capped(&c.rest, vc, TERMINAL)
    } else {
        0.0
    };
    Some(base_disc + round10((c.fx - c.disc) * 0.7))
}

pub fn triton_holiday(steps: &[Step], vc: VehicleClass) -> Option<f64> {
    if vc != VehicleClass::Light && vc != VehicleClass::Ordinary {
        return None;
    }
    let c = triton_calc(steps, vc)?;
    let base_disc = if c.has_rest {
        holiday_fare(&c.rest, vc, TERMINAL)?
    } else {
        0.0
    };
    Some(base_disc + round10((c.fx - c.disc) * 0.7))
}

// 座標系（四国）
const HOPS: &[(&str, &str, f64)] = &[
    ("大野原", "さぬき豊中", 9.1),
    ("さぬき豊中", "三豊鳥坂", 6.8),
    ("三豊鳥坂", "善通寺", 7.8),
    ("善通寺", "坂出", 9.6),
    ("坂出", "府中湖スマート", 8.7),
    ("府中湖スマート", "高松西", 7.4),
    ("高松西", "高松檀紙", 2.5),
    ("高松檀紙", "高松中央", 6.5),
    ("高松中央", "高松東", 4.5),
    ("高松東", "さぬき三木", 2.3),
    ("さぬき三木", "志度", 4.7),
    ("志度", "津田寒川", 3.4),
    ("津田寒川", "津田東", 5.2),
    ("津田東", "白鳥大内", 7.7),
    ("白鳥大内", "引田", 5.2),
    ("引田", "板野", 12.8),
    ("板野", "鳴門", 10.5),
];

fn coord_map() -> &'static HashMap<String, f64> {
    static M: OnceLock<HashMap<String, f64>> = OnceLock::new();
    M.get_or_init(|| {
        let mut m = HashMap::new();
        m.insert("大野原".to_string(), 0.0);
        for (w, e, km) in HOPS {
            let v = m[*w] + km;
            m.insert(e.to_string(), v);
        }
        m
    })
}

fn coord2fac() -> &'static HashMap<String, String> {
    static M: OnceLock<HashMap<String, String>> = OnceLock::new();
    M.get_or_init(|| {
        // TS: Object.entries(COORD) の挿入順は 大野原→各東端。同一キー衝突時は後勝ち。
        let mut m = HashMap::new();
        let coord = coord_map();
        let mut order: Vec<&str> = vec!["大野原"];
        for (_, e, _) in HOPS {
            order.push(e);
        }
        for k in order {
            let v = coord[k];
            m.insert(js_num_str(js_round(v * 10.0) / 10.0), k.to_string());
        }
        m
    })
}

fn bcoord(fac: &str) -> Option<f64> {
    match fac {
        "いよ小松" => Some(0.0),
        "いよ小松北" => Some(1.0),
        "東予丹原" => Some(4.0),
        "今治湯ノ浦" => Some(13.0),
        _ => None,
    }
}

fn bcoord2fac(coord_str: &str) -> Option<&'static str> {
    match coord_str {
        "0" => Some("いよ小松"),
        "1" => Some("いよ小松北"),
        "4" => Some("東予丹原"),
        "13" => Some("今治湯ノ浦"),
        _ => None,
    }
}

fn bstep(from: &str, to: &str) -> Option<(f64, f64, f64)> {
    // BSTEPS（無順序キー）。両方向を引く。
    let entries: [(&str, &str, (f64, f64, f64)); 5] = [
        ("東予丹原", "いよ小松北", (3.0, 1.0, 4.0)),
        ("東予丹原", "今治湯ノ浦", (9.0, 4.0, 13.0)),
        ("いよ小松北", "今治湯ノ浦", (12.0, 1.0, 13.0)),
        ("川内", "東予丹原", (4.0, 0.0, 4.0)),
        ("東予丹原", "いよ西条", (4.0, 0.0, 4.0)),
    ];
    for (a, b, v) in entries {
        if (from == a && to == b) || (from == b && to == a) {
            return Some(v);
        }
    }
    None
}

pub enum FixedTableKind {
    Tsuda,
    Imabari,
}

pub struct FixedSplit {
    pub rest: Vec<Segment>,
    pub fixed: Vec<(FixedTableKind, String, String)>,
}

pub fn split_path(steps: &[Step]) -> Option<FixedSplit> {
    let coord = coord_map();
    let sec_lo = coord["高松東"];
    let sec_hi = coord["津田東"];
    let mut rest: Vec<Segment> = Vec::new();
    let mut t_lo: Option<f64> = None;
    let mut t_hi: Option<f64> = None;
    let mut b_lo: Option<f64> = None;
    let mut b_hi: Option<f64> = None;
    for s in steps {
        let mut rkm = s.km;
        if &*s.route == "TAKAMATSU" {
            if let (Some(&ca), Some(&cb)) =
                (coord.get(&*s.from_fac), coord.get(&*s.to_fac))
            {
                let lo = ca.min(cb);
                let hi = ca.max(cb);
                let olo = lo.max(sec_lo);
                let ohi = hi.min(sec_hi);
                if ohi > olo + 1e-9 {
                    t_lo = Some(match t_lo {
                        None => olo,
                        Some(x) => x.min(olo),
                    });
                    t_hi = Some(match t_hi {
                        None => ohi,
                        Some(x) => x.max(ohi),
                    });
                    rkm -= ohi - olo;
                }
            }
        }
        if let Some((bkm, blo, bhi)) = bstep(&s.from_fac, &s.to_fac) {
            b_lo = Some(match b_lo {
                None => blo,
                Some(x) => x.min(blo),
            });
            b_hi = Some(match b_hi {
                None => bhi,
                Some(x) => x.max(bhi),
            });
            rkm -= bkm;
        }
        if rkm > 1e-9 {
            rest.push(Segment {
                km: rkm,
                cls: s.cls,
                route: Some(s.route.clone()),
            });
        } else if rkm < -1e-9 {
            return None;
        }
    }
    let mut fixed: Vec<(FixedTableKind, String, String)> = Vec::new();
    if let (Some(tlo), Some(thi)) = (t_lo, t_hi) {
        let fa = coord2fac().get(&js_num_str(js_round(tlo * 10.0) / 10.0))?;
        let fb = coord2fac().get(&js_num_str(js_round(thi * 10.0) / 10.0))?;
        fixed.push((FixedTableKind::Tsuda, fa.clone(), fb.clone()));
    }
    if let (Some(blo), Some(bhi)) = (b_lo, b_hi) {
        let _ = bcoord; // BCOORD は座標定義として保持（判定は BSTEPS 経由）
        let fa = bcoord2fac(&js_num_str(blo))?;
        let fb = bcoord2fac(&js_num_str(bhi))?;
        fixed.push((
            FixedTableKind::Imabari,
            fa.to_string(),
            fb.to_string(),
        ));
    }
    Some(FixedSplit { rest, fixed })
}

pub fn overlaps_fixed(steps: &[Step]) -> bool {
    match split_path(steps) {
        Some(sp) => !sp.fixed.is_empty(),
        None => false,
    }
}

fn table_for(kind: &FixedTableKind) -> &'static FixedTable {
    match kind {
        FixedTableKind::Tsuda => fixed_tsuda(),
        FixedTableKind::Imabari => fixed_imabari(),
    }
}

/// 税込・未丸め額
fn unrounded(segs: &[Segment], vc: VehicleClass, etc: bool) -> f64 {
    let d: f64 = segs.iter().map(|s| s.km).sum();
    if d <= 0.0 {
        return 0.0;
    }
    let mut v = 0.0;
    for s in segs {
        let cls: RateClass = if etc
            && matches!(s.cls, RateClass::Special | RateClass::Kanmon | RateClass::Hannawa)
        {
            RateClass::Normal
        } else {
            s.cls
        };
        v += s.km * rate(cls, vc, false);
    }
    (taper(d) * v + TERMINAL) * TAX
}

pub fn fixed_normal(steps: &[Step], vc: VehicleClass) -> Option<f64> {
    let sp = split_path(steps)?;
    let mut tot = if !sp.rest.is_empty() {
        base_fare(&sp.rest, vc, false, TERMINAL)
    } else {
        0.0
    };
    for (kind, fa, fb) in &sp.fixed {
        tot += fx_inc(table_for(kind), fa, fb, vc)?;
    }
    Some(tot)
}

pub fn fixed_midnight(steps: &[Step], vc: VehicleClass) -> Option<f64> {
    let sp = split_path(steps)?;
    let ru = unrounded(&sp.rest, vc, true);
    let mut tot = if !sp.rest.is_empty() {
        round10(ru * 0.7)
    } else {
        0.0
    };
    for (kind, fa, fb) in &sp.fixed {
        let p = fx_pre(table_for(kind), fa, fb, vc)?;
        tot += round10(round10(p * TAX) * 0.7);
    }
    Some(tot)
}

pub fn fixed_holiday(steps: &[Step], vc: VehicleClass) -> Option<f64> {
    if vc != VehicleClass::Light && vc != VehicleClass::Ordinary {
        return None;
    }
    let sp = split_path(steps)?;
    let ru = unrounded(&sp.rest, vc, true);
    let mut tot = if !sp.rest.is_empty() {
        round10(ru * 0.7)
    } else {
        0.0
    };
    for (kind, fa, fb) in &sp.fixed {
        let p = fx_pre(table_for(kind), fa, fb, vc)?;
        tot += round10(round10(p * TAX) * 0.7);
    }
    Some(tot)
}

// 広島岩国道路 (FIX49)
fn iwakuni_coord(fac: &str) -> Option<f64> {
    match fac {
        "五日市" => Some(0.0),
        "宮島スマート" => Some(10.0),
        "廿日市" => Some(14.2),
        "大野" => Some(18.9),
        "大竹" => Some(27.2),
        "岩国" => Some(36.5),
        _ => None,
    }
}

const IWAKUNI_SEC_LO: f64 = 14.2;
const IWAKUNI_SEC_HI: f64 = 27.9;

fn iwakuni_fac_at(coord_str: &str) -> Option<&'static str> {
    match coord_str {
        "14.2" => Some("廿日市JCT"),
        "18.9" => Some("大野"),
        "27.2" => Some("大竹"),
        "27.9" => Some("大竹JCT"),
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct IwakuniFare {
    n: f64,
    e: f64,
}

/// [ordinary, large, extra_large]
fn iwakuni_table() -> &'static HashMap<(String, String), [IwakuniFare; 3]> {
    static T: OnceLock<HashMap<(String, String), [IwakuniFare; 3]>> = OnceLock::new();
    T.get_or_init(|| {
        let rows: [(&str, &str, [(f64, f64); 3]); 9] = [
            ("廿日市", "大野", [(370.0, 260.0), (520.0, 370.0), (1250.0, 700.0)]),
            ("廿日市", "大竹", [(730.0, 520.0), (1050.0, 730.0), (2520.0, 1320.0)]),
            ("廿日市", "大竹JCT", [(760.0, 520.0), (1150.0, 750.0), (2740.0, 1370.0)]),
            ("廿日市JCT", "大野", [(340.0, 100.0), (520.0, 210.0), (1260.0, 360.0)]),
            ("廿日市JCT", "大竹", [(700.0, 320.0), (1050.0, 580.0), (2530.0, 980.0)]),
            ("廿日市JCT", "大竹JCT", [(780.0, 370.0), (1150.0, 610.0), (2720.0, 1020.0)]),
            ("大野", "大竹", [(370.0, 260.0), (520.0, 370.0), (1250.0, 780.0)]),
            ("大野", "大竹JCT", [(390.0, 210.0), (620.0, 390.0), (1470.0, 670.0)]),
            ("大竹", "大竹JCT", [(30.0, 0.0), (100.0, 20.0), (220.0, 50.0)]),
        ];
        let mut m = HashMap::new();
        for (a, b, v) in rows {
            m.insert(
                (a.to_string(), b.to_string()),
                [
                    IwakuniFare { n: v[0].0, e: v[0].1 },
                    IwakuniFare { n: v[1].0, e: v[1].1 },
                    IwakuniFare { n: v[2].0, e: v[2].1 },
                ],
            );
        }
        m
    })
}

fn iwakuni_row(vc: VehicleClass) -> usize {
    match vc {
        VehicleClass::Large => 1,
        VehicleClass::ExtraLarge => 2,
        _ => 0,
    }
}

pub struct IwakuniSplit {
    pub rest: Vec<Segment>,
    pub entry: String,
    pub exit: String,
}

pub fn iwakuni_split(steps: &[Step]) -> Option<IwakuniSplit> {
    let mut rest: Vec<Segment> = Vec::new();
    let mut first_contact: Option<f64> = None;
    let mut last_contact: Option<f64> = None;
    let mut first_fac: Option<String> = None;
    let mut last_fac: Option<String> = None;
    for s in steps {
        let mut rkm = s.km;
        let in_routes = &*s.route == "SANYO" || &*s.route == "HIROSHIMA_IWAKUNI";
        if in_routes {
            if let (Some(a), Some(b)) =
                (iwakuni_coord(&s.from_fac), iwakuni_coord(&s.to_fac))
            {
                let lo = a.min(b);
                let hi = a.max(b);
                let olo = lo.max(IWAKUNI_SEC_LO);
                let ohi = hi.min(IWAKUNI_SEC_HI);
                if ohi > olo + 1e-9 {
                    let mut sec_km = ohi - olo;
                    if &*s.from_fac == "廿日市" || &*s.to_fac == "廿日市" {
                        sec_km += (s.km - (hi - lo)).max(0.0);
                    }
                    rkm -= sec_km;
                    let (c0, c1) = if a <= b { (olo, ohi) } else { (ohi, olo) };
                    let fac_at = |coord: f64, at_start: bool| -> String {
                        if at_start && coord == a {
                            return s.from_fac.to_string();
                        }
                        if !at_start && coord == b {
                            return s.to_fac.to_string();
                        }
                        iwakuni_fac_at(&js_num_str(coord))
                            .unwrap_or("")
                            .to_string()
                    };
                    if first_contact.is_none() {
                        first_contact = Some(c0);
                        first_fac = Some(fac_at(c0, true));
                    }
                    last_contact = Some(c1);
                    last_fac = Some(fac_at(c1, false));
                }
            }
        }
        if rkm > 1e-9 {
            rest.push(Segment {
                km: rkm,
                cls: s.cls,
                route: Some(s.route.clone()),
            });
        } else if rkm < -1e-9 {
            return None;
        }
    }
    let first_fac = first_fac?;
    let last_fac = last_fac?;
    if first_contact.is_none() || last_contact.is_none() {
        return None;
    }
    if first_fac.is_empty() || last_fac.is_empty() {
        return None;
    }
    Some(IwakuniSplit {
        rest,
        entry: first_fac,
        exit: last_fac,
    })
}

pub fn overlaps_iwakuni(steps: &[Step]) -> bool {
    match iwakuni_split(steps) {
        Some(sp) => {
            let t = iwakuni_table();
            t.contains_key(&(sp.entry.clone(), sp.exit.clone()))
                || t.contains_key(&(sp.exit, sp.entry))
        }
        None => false,
    }
}

fn iwakuni_fare(sp: &IwakuniSplit, vc: VehicleClass) -> Option<IwakuniFare> {
    let t = iwakuni_table();
    let row = t
        .get(&(sp.entry.clone(), sp.exit.clone()))
        .or_else(|| t.get(&(sp.exit.clone(), sp.entry.clone())))?;
    Some(row[iwakuni_row(vc)])
}

pub fn iwakuni_normal(steps: &[Step], vc: VehicleClass, etc: bool) -> Option<f64> {
    let sp = iwakuni_split(steps)?;
    let f = iwakuni_fare(&sp, vc)?;
    let base = if !sp.rest.is_empty() {
        base_fare(&sp.rest, vc, etc, TERMINAL)
    } else {
        0.0
    };
    Some(base + if etc { f.e } else { f.n })
}

pub fn iwakuni_midnight(steps: &[Step], vc: VehicleClass) -> Option<f64> {
    let sp = iwakuni_split(steps)?;
    let f = iwakuni_fare(&sp, vc)?;
    let ru = unrounded(&sp.rest, vc, true);
    let base = if !sp.rest.is_empty() {
        round10(ru * 0.7)
    } else {
        0.0
    };
    Some(base + round10(f.e * 0.7))
}

pub fn iwakuni_holiday(steps: &[Step], vc: VehicleClass) -> Option<f64> {
    if vc != VehicleClass::Light && vc != VehicleClass::Ordinary {
        return None;
    }
    let sp = iwakuni_split(steps)?;
    let f = iwakuni_fare(&sp, vc)?;
    let ru = unrounded(&sp.rest, vc, true);
    let base = if !sp.rest.is_empty() {
        round10(ru * 0.7)
    } else {
        0.0
    };
    Some(base + round10(f.e * 0.7))
}

// ---------------------------------------------------------------- 深川留萌道 (S)
// fixed.ts の深川留萌道均一区間モデルの移植。深川JCT—深川西IC 4.4km は
// 一般有料道路の均一料金（税込 軽100/普通160/中型210/大型260/特大420円。
// 現行公式料金表PDFでは直接確認できておらず、公表ペア35件と公式料金
// 検索の対象4件からの逆算。詳細は TS fixed.ts のコメント参照）。
// 深夜・休日は合計額×0.7（公表ペア35件で裏付け）。
pub const FUKAGAWA_FLAT: [f64; 5] = [100.0, 160.0, 210.0, 260.0, 420.0];

pub struct FukagawaSplit {
    pub rest: Vec<Segment>,
    pub count: usize,
}

fn is_fukagawa_step(s: &Step) -> bool {
    &*s.route == "FUKAGAWA_RUMOI"
        && ((&*s.from_fac == "深川JCT" && &*s.to_fac == "深川西")
            || (&*s.from_fac == "深川西" && &*s.to_fac == "深川JCT"))
}

pub fn fukagawa_split(steps: &[Step]) -> Option<FukagawaSplit> {
    let mut rest = Vec::new();
    let mut count = 0usize;
    for s in steps {
        if is_fukagawa_step(s) {
            count += 1;
        } else {
            rest.push(Segment {
                km: s.km,
                cls: s.cls,
                route: Some(s.route.clone()),
            });
        }
    }
    if count == 0 {
        return None;
    }
    Some(FukagawaSplit { rest, count })
}

pub fn overlaps_fukagawa(steps: &[Step]) -> bool {
    steps.iter().any(is_fukagawa_step)
}

pub fn fukagawa_normal(steps: &[Step], vc: VehicleClass, etc: bool) -> Option<f64> {
    let sp = fukagawa_split(steps)?;
    let base = if !sp.rest.is_empty() {
        base_fare(&sp.rest, vc, etc, TERMINAL)
    } else {
        0.0
    };
    Some(base + FUKAGAWA_FLAT[vc.idx()] * sp.count as f64)
}

pub fn fukagawa_midnight(steps: &[Step], vc: VehicleClass) -> Option<f64> {
    fukagawa_normal(steps, vc, true).map(|total| round10(total * 0.7))
}

pub fn fukagawa_holiday(steps: &[Step], vc: VehicleClass) -> Option<f64> {
    if vc != VehicleClass::Light && vc != VehicleClass::Ordinary {
        return None;
    }
    fukagawa_normal(steps, vc, true).map(|total| round10(total * 0.7))
}

#[cfg(test)]
mod fukagawa_tests {
    use super::*;
    use crate::types::RateClass;
    use std::sync::Arc;

    fn step(km: f64, route: &str, from: &str, to: &str) -> Step {
        Step {
            km,
            cls: RateClass::Normal,
            route: Arc::from(route),
            from_fac: Arc::from(from),
            to_fac: Arc::from(to),
        }
    }

    #[test]
    fn pippu_to_fukagawa_nishi_ordinary() {
        let steps = vec![
            step(10.7, "DOO", "比布JCT", "旭川北"),
            step(8.5, "DOO", "旭川北", "旭川鷹栖"),
            step(26.7, "DOO", "旭川鷹栖", "深川"),
            step(5.1, "DOO", "深川", "深川JCT"),
            step(4.4, "FUKAGAWA_RUMOI", "深川JCT", "深川西"),
        ];
        assert!(overlaps_fukagawa(&steps));
        assert_eq!(fukagawa_normal(&steps, VehicleClass::Ordinary, false), Some(1710.0));
        assert_eq!(fukagawa_midnight(&steps, VehicleClass::Ordinary), Some(1200.0));
        assert_eq!(fukagawa_holiday(&steps, VehicleClass::Ordinary), Some(1200.0));
    }

    #[test]
    fn fukagawa_to_chippubetsu_extra_large() {
        let steps = vec![
            step(5.1, "DOO", "深川", "深川JCT"),
            step(4.4, "FUKAGAWA_RUMOI", "深川JCT", "深川西"),
        ];
        assert_eq!(fukagawa_normal(&steps, VehicleClass::ExtraLarge, false), Some(960.0));
        assert_eq!(fukagawa_midnight(&steps, VehicleClass::ExtraLarge), Some(670.0));
        assert_eq!(fukagawa_holiday(&steps, VehicleClass::ExtraLarge), None);
    }

    #[test]
    fn section_only_is_flat() {
        let steps = vec![step(4.4, "FUKAGAWA_RUMOI", "深川JCT", "深川西")];
        assert_eq!(fukagawa_normal(&steps, VehicleClass::Light, false), Some(100.0));
        assert_eq!(fukagawa_normal(&steps, VehicleClass::Ordinary, false), Some(160.0));
        assert_eq!(fukagawa_normal(&steps, VehicleClass::Medium, false), Some(210.0));
        assert_eq!(fukagawa_normal(&steps, VehicleClass::Large, false), Some(260.0));
        assert_eq!(fukagawa_normal(&steps, VehicleClass::ExtraLarge, false), Some(420.0));
    }
}
