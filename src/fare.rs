// fare.ts の移植（departure=null 前提。conditions/applied/holidays は
// 事前計算で使わないため未移植。評価順・予算・ガードは TS と同一）
use crate::data::Store;
use crate::engine::*;
use crate::fixed::*;
use crate::graph::{AdjEntry, CandidatePath, Graph};
use crate::shard::BreakdownRow;
use crate::types::*;
use indexmap::{IndexMap, IndexSet};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct FareBody {
    pub source: &'static str,
    pub distance_km: Option<f64>,
    pub fares: FareSet,
    pub breakdown: Vec<BreakdownRow>,
    pub passed: Vec<(String, String)>,
}

pub enum FareResult {
    Ok(FareBody),
    Err(String),
}

/// 経路選択基準。フラグ etc_priority（src/flags.rs）で切り替える。
/// ON（7e194d8、2026-12-27 決定）: ETC→通常→距離の辞書式キー。
/// OFF（既定、2026-12-28 ユーザー決定で通常優先に戻した）:
/// 7e194d8 以前の意味論に各比較箇所で戻す。旧意味論は箇所ごとに
/// 異なり一様な辞書式ではなかった点に注意:
///   - leg候補選択・ゲートウェイ組み合わせ: 通常料金のみ
///     （同額は先勝ち、ETC・距離のタイブレークなし）
///   - compose light/heavy: 探索モードのスロットのみ
///   - compose/kv のモード順: Normal を先に試し、成功したら
///     Etc を試さない（両モード比較をしない）
///   - kv対composition: 通常→ETC（距離なし、同点は kv 側）
///   - P3採用ゲート: 通常が厳密に安く、ETC・深夜・休日を
///     悪化させない
///   - 国道7号合成: 基準スロット順 通常→ETC→深夜→休日、
///     方向選択は最初の非nullスロットの安い方
///   - 代理コスト: 現金単価
/// null スロットは最悪（INFINITY）として扱う。深夜・休日は
/// ETC割引の派生スロットのため選択基準には入れず、P3採用ゲートと
/// 国道7号合成採用の「他スロットを悪化させない」条件でのみ守る。
fn etc_priority() -> bool {
    crate::flags::flags().etc_priority
}

/// 方向フィルタを候補段階で適用するか。方向判定修正（4ae05b5）
/// 以降は fallback の有無によらず適用する。フラグ dir_verdict
/// OFF 時は旧 FIX70 意味論に戻し、fallback=true の再試行でのみ
/// 適用する（fallback=false では方向フィルタを一切しない）。
fn dir_filter_active(fallback: bool) -> bool {
    fallback || crate::flags::flags().dir_verdict
}

/// 辞書式キー。etc_priority=true: (ETC, 通常, 距離)、
/// false: (通常, ETC, 距離)。ただし通常優先の旧意味論が
/// 通常のみだった箇所ではこのキーを使わず通常だけで比べる
/// （上記一覧参照）。
fn fare_key_with(etc_priority: bool, fares: &FareSet, dist: f64) -> (f64, f64, f64) {
    let normal = fares.normal.unwrap_or(f64::INFINITY);
    let etc = fares.etc.unwrap_or(f64::INFINITY);
    if etc_priority {
        (etc, normal, dist)
    } else {
        (normal, etc, dist)
    }
}

fn fare_key(fares: &FareSet, dist: f64) -> (f64, f64, f64) {
    fare_key_with(etc_priority(), fares, dist)
}

/// normal_pool_fix: 「候補は比較して選ぶ」原則を通常段へ広げる。
/// 通常優先でも、モード間（Normal/Etc・b'有無）・段間
/// （composition(false)/kv初期チェーン/composition(true)）の
/// 最初勝ちをやめ、全候補を fare_key で比較して選ぶ。
/// null スロットの原則: 主スロット（通常優先では通常）が null の
/// 候補は INF 扱いで、主スロットを持つ候補を押しのけない
/// （idx1352: 通常枠nullの Normal モード救済候補が、ETC枠の
/// 安い Etc モード回答を最初勝ちで押しのけた型）。両候補とも
/// 主スロット null のときだけ次スロット（ETC）で比べる。
/// これは通常優先の範囲内の比較であり ETC優先ではない。
fn normal_pool_fix() -> bool {
    crate::flags::flags().normal_pool_fix
}

thread_local! {
    /// 現在の OD が ETC専用端点（最終回答で通常枠が抑制される）
    /// か。get_fare_checked_attempt が get_fare_inner 呼び出しの
    /// 前後で設定・復元する。
    static ETC_ONLY_SELECT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// 候補選択キー。normal_pool_fix かつ ETC専用端点の OD では、
/// 最終回答で抑制される通常枠で比べると ETC が高い候補を選ぶ
/// （601/1187型: 通常枠は安いが抑制され、ETC値上げだけが残る）
/// ため、ETC→通常→距離で比べる。通常枠が実際に提示される
/// OD では従来どおり通常優先（fare_key）。null は INF。
///
/// slot_null_avoid 時は深夜・休日枠の null 化を避けるため、
/// 主スロットを1,000円帯（切り上げ）で比べ、帯内では深夜・
/// 休日 null 数（少ない方）→主スロット実額→次スロット→距離
/// の順で比べる。主スロット優先は維持するが、帯内の主スロット
/// 差（最大で1,000円未満）では枠の欠落回避を優先する。深夜・
/// 休日割引額は通常数千円規模であり、主スロットが数百円安い
/// 代わりに割引枠が消える候補は、割引時間帯の利用者にとって
/// 実質値上げになるため。帯を跨ぐ主スロット差では従来どおり
/// 主スロットの安い候補が勝つ（値下げを大きく削らない）。
/// 帯境界では数十円の差でも帯が変わる境界効果がある。
fn fare_key_select(fares: &FareSet, dist: f64) -> (f64, u8, f64, f64, f64) {
    let (main, secondary, dist) =
        if normal_pool_fix() && ETC_ONLY_SELECT.with(|c| c.get()) {
            fare_key_with(true, fares, dist)
        } else {
            fare_key(fares, dist)
        };
    if crate::flags::flags().slot_null_avoid {
        let band = if main.is_finite() {
            (main / 1000.0).ceil() * 1000.0
        } else {
            f64::INFINITY
        };
        let nulls = fares.midnight.is_none() as u8 + fares.holiday.is_none() as u8;
        (band, nulls, main, secondary, dist)
    } else {
        (main, 0, main, secondary, dist)
    }
}

/// 段・モード候補のトレース（RSFARE_TRACE_STAGE=1 のときのみ）。
fn trace_stage(label: &str, fares: Option<&FareSet>, dist: Option<f64>) {
    if std::env::var_os("RSFARE_TRACE_STAGE").is_some() {
        match fares {
            Some(f) => eprintln!(
                "TRACE {label} normal={:?} etc={:?} dist={:?}",
                f.normal, f.etc, dist
            ),
            None => eprintln!("TRACE {label} none"),
        }
    }
}

/// leg候補棄却の診断（RSFARE_DEBUG_LEG=from>to のときのみ）。
fn debug_leg(a: &str, b: &str) -> bool {
    std::env::var("RSFARE_DEBUG_LEG")
        .map(|v| v == format!("{a}>{b}"))
        .unwrap_or(false)
}

/// leg候補が現行 best より良いか。ETC優先時は辞書式キー、
/// 通常優先（旧意味論）は通常料金のみ（同額は先勝ち）。
/// priced 候補は通常料金が非nullであることが前提
/// （price_candidates が通常null候補を除外する）。
fn leg_candidate_better(new: &FareSet, new_dist: f64, best: &FareSet, best_dist: f64) -> bool {
    if etc_priority() {
        fare_key(new, new_dist) < fare_key(best, best_dist)
    } else if normal_pool_fix() && ETC_ONLY_SELECT.with(|c| c.get()) {
        // ETC専用端点ODでは通常枠が最終回答で抑制されるため、
        // leg候補もETCで比べる（fare_key_selectと同一基準）。
        // 通常料金だけで選ぶと、通常は安いがETCが高い候補が
        // ETC値上げだけを残す型が出る（千葉東金着のetc_only型）。
        fare_key_select(new, new_dist) < fare_key_select(best, best_dist)
    } else {
        new.normal.unwrap() < best.normal.unwrap()
    }
}

fn node_ref(store: &Store, graph: Option<&Graph>, id: &str) -> (String, String, String) {
    // (name, route, company)
    if let Some(&i) = store.meta.node_by_id.get(id) {
        let n = &store.meta.nodes[i];
        return (n.name.clone(), n.route.clone(), n.company.clone());
    }
    match graph.and_then(|g| g.node_meta.get(id)) {
        Some(g) => (g.name.clone(), g.route.clone(), g.company.clone()),
        None => (id.to_string(), String::new(), String::new()),
    }
}

fn node_name(store: &Store, graph: Option<&Graph>, id: &str) -> String {
    if let Some(&i) = store.meta.node_by_id.get(id) {
        return store.meta.nodes[i].name.clone();
    }
    graph
        .and_then(|g| g.node_meta.get(id))
        .map(|g| g.name.clone())
        .unwrap_or_else(|| id.to_string())
}

fn graph_dist_km(graph: Option<&Graph>, a: &str, b: &str) -> f64 {
    // TS graphDistKm（2026-12-20）: 距離未登録 leg をグラフ最短距離で補完
    if a == b {
        return 0.0;
    }
    match graph.and_then(|g| g.shortest_path(a, b)) {
        Some((dist, _)) => js_round(dist * 10.0) / 10.0,
        None => 0.0,
    }
}

// 距離欠損の機械補完（2026-12-21）。TS estDistKm と同一計算:
// 公式距離（ペア表 d / グラフ最短距離）が無い leg は両端座標の
// 直線距離×1.3 で埋める。料金には触れない。
/// 端点座標の直線距離km（haversine）。座標欠落時は0。
fn straight_dist_km(store: &Store, a: &str, b: &str) -> f64 {
    if a == b {
        return 0.0;
    }
    let na = store.meta.node_by_id.get(a).map(|&i| &store.meta.nodes[i]);
    let nb = store.meta.node_by_id.get(b).map(|&i| &store.meta.nodes[i]);
    let (na, nb) = match (na, nb) {
        (Some(x), Some(y)) => (x, y),
        _ => return 0.0,
    };
    let (lat1, lon1, lat2, lon2) = match (na.lat, na.lon, nb.lat, nb.lon) {
        (Some(a), Some(b), Some(c), Some(d)) => (a, b, c, d),
        _ => return 0.0,
    };
    let rad = std::f64::consts::PI / 180.0;
    let h = ((lat2 - lat1) * rad / 2.0).sin().powi(2)
        + (lat1 * rad).cos() * (lat2 * rad).cos() * ((lon2 - lon1) * rad / 2.0).sin().powi(2);
    6371.0 * 2.0 * h.sqrt().asin()
}

fn est_dist_km(store: &Store, a: &str, b: &str) -> f64 {
    if a == b {
        return 0.0;
    }
    let straight = straight_dist_km(store, a, b);
    if straight <= 0.0 {
        // 座標欠落（straight=0で a!=b）は従来どおり0、
        // 同座標ツインは下限0.1km（TS estDistKm と同一）。
        let known = |id: &str| {
            store
                .meta
                .node_by_id
                .get(id)
                .map(|&i| &store.meta.nodes[i])
                .map(|n| n.lat.is_some() && n.lon.is_some())
                .unwrap_or(false)
        };
        return if known(a) && known(b) { 0.1 } else { 0.0 };
    }
    (js_round(straight * 1.3 * 10.0) / 10.0).max(0.1)
}

/// leg 距離の決定: ペア表 d → グラフ最短距離 → 座標補完（TS legDistKm）。
fn leg_dist_km(
    store: &Store,
    graph: Option<&Graph>,
    a: &str,
    b: &str,
    pair_d: Option<f64>,
) -> f64 {
    if let Some(d) = pair_d {
        if d > 0.0 {
            return d;
        }
    }
    let gd = graph_dist_km(graph, a, b);
    if gd > 0.0 {
        gd
    } else {
        est_dist_km(store, a, b)
    }
}

pub fn formula_fare(segs: &[Segment], vc: VehicleClass, terminal: f64) -> FareSet {
    FareSet {
        normal: Some(
            takaido_normal(segs, vc, false)
                .unwrap_or_else(|| base_fare(segs, vc, false, terminal)),
        ),
        etc: Some(
            takaido_normal(segs, vc, true)
                .unwrap_or_else(|| base_fare(segs, vc, true, terminal)),
        ),
        midnight: Some(
            takaido_midnight(segs, vc)
                .unwrap_or_else(|| midnight_fare_capped(segs, vc, terminal)),
        ),
        holiday: takaido_holiday(segs, vc).or_else(|| holiday_fare(segs, vc, terminal)),
    }
}

fn formula_fare_raw(segs: &[Segment], vc: VehicleClass, terminal: f64) -> (f64, f64) {
    (
        takaido_normal_raw(segs, vc, false)
            .unwrap_or_else(|| base_fare_raw(segs, vc, false, terminal)),
        takaido_normal_raw(segs, vc, true)
            .unwrap_or_else(|| base_fare_raw(segs, vc, true, terminal)),
    )
}

pub fn route_fare(steps: &[Step], vc: VehicleClass, terminal: f64) -> FareSet {
    let segs: Vec<Segment> = steps
        .iter()
        .map(|s| Segment {
            km: s.km,
            cls: s.cls,
            route: Some(s.route.clone()),
        })
        .collect();
    if overlaps_triton(steps) {
        return FareSet {
            normal: triton_normal(steps, vc, false),
            etc: triton_normal(steps, vc, true),
            midnight: triton_midnight(steps, vc),
            holiday: triton_holiday(steps, vc),
        };
    }
    if overlaps_fixed(steps) {
        return FareSet {
            normal: fixed_normal(steps, vc),
            etc: Some(base_fare(&segs, vc, true, TERMINAL)),
            midnight: fixed_midnight(steps, vc),
            holiday: fixed_holiday(steps, vc),
        };
    }
    if overlaps_iwakuni(steps) {
        return FareSet {
            normal: iwakuni_normal(steps, vc, false),
            etc: iwakuni_normal(steps, vc, true),
            midnight: iwakuni_midnight(steps, vc),
            holiday: iwakuni_holiday(steps, vc),
        };
    }
    if overlaps_fukagawa(steps) {
        // 深川留萌道均一区間（深川JCT—深川西 4.4km）の分割モデル。
        // 他 atom と重なる経路は composed_route_fare 側で atom 合成する。
        return FareSet {
            normal: fukagawa_normal(steps, vc, false),
            etc: fukagawa_normal(steps, vc, true),
            midnight: fukagawa_midnight(steps, vc),
            holiday: fukagawa_holiday(steps, vc),
        };
    }
    formula_fare(&segs, vc, terminal)
}

const SECTION_FARE_ROUTES: &[&str] = &[
    "KENODO",
    "KEN_O",
    "GAIKAN",
    "MEIKAN",
    "HIGASHI_MITO",
    "KEIYO",
    "CHIBA_TOGANE",
    "FUTTSU_TATEYAMA",
    "TATEYAMA",
    "DAISANKEIHIN",
    "YOKOHAMA_SHINDO",
    "YOKOYOKO",
    "SENDAI_HOKUBU",
    "SENDAI_NANBU",
    "SENDAI_TOBU",
    "SANRIKU",
    "HIROSHIMA_IWAKUNI",
];

// 鶴岡JCTハーフJCTの国道7号経由（降りて乗り直し）分割。TS fare.ts の
// ROUTE7_SPLIT_NODES と同一モデル。鶴岡JCT (NITTOKU-01) は山形方面⇔
// 温海方面が通行不可で、公式案内は鶴岡IC (YAMAGATA-12) / 鶴岡西IC
// (SUPP-FREE19-057) で降りて国道7号 (3.9km・0円) を経由し乗り直す形
// （NEXCO東日本プレスリリース2012-02-22、山形県公式ページ令和7年
// 9月26日時点。2026-12-25確認）。グラフ辺は route="ROUTE7"、
// parts=[] の無料辺だが、単なる無料辺として前後の有料区間を1回の
// 算式プールに混ぜるとターミナルチャージ・長距離逓減・10円丸めが
// 1回分しか効かず公式の2区間合算より安くなるため、
// composed_route_fare はこのホップで経路を料金区間に分割し、区間
// ごとに独立に価格付けして合算する。無関係ODの近道として使われる
// 場合も同じ分割が効く。深夜・休日割引は区間ごとに判定して合算し、
// 区間に割引値が無い場合はその区間のETC通常料金を充てる（休日は
// 軽・普通のみフォールバック、中型以上は全区間に登録値がある場合
// のみ合算）。割引の時刻判定は既存モデルどおり出発条件バケットで
// 全区間共通（区間ごとの通過時刻は未モデル化・未確認）。
pub const ROUTE7_SPLIT_NODES: (&str, &str) = ("YAMAGATA-12", "SUPP-FREE19-057");

pub fn is_route7_hop(from: &str, to: &str) -> bool {
    let (a, b) = ROUTE7_SPLIT_NODES;
    (from == a && to == b) || (from == b && to == a)
}

pub fn path_uses_route7(path: &[String]) -> bool {
    path.windows(2).any(|w| is_route7_hop(&w[0], &w[1]))
}

/// 経路を国道7号ホップで料金区間（部分経路）に分割する。
pub fn split_path_at_route7(path: &[String]) -> Vec<Vec<String>> {
    let mut subs: Vec<Vec<String>> = Vec::new();
    let mut cur: Vec<String> = if path.is_empty() {
        Vec::new()
    } else {
        vec![path[0].clone()]
    };
    let mut split = false;
    for i in 0..path.len().saturating_sub(1) {
        if is_route7_hop(&path[i], &path[i + 1]) {
            subs.push(cur);
            cur = vec![path[i + 1].clone()];
            split = true;
        } else {
            cur.push(path[i + 1].clone());
        }
    }
    if !split {
        return vec![path.to_vec()];
    }
    subs.push(cur);
    subs
}

/// 分割区間の FareSet 合算（上記コメントの割引規則）。
pub fn sum_split_fare_sets(legs: &[FareSet], vc: VehicleClass) -> FareSet {
    fn sum_or_null(vals: &[Option<f64>]) -> Option<f64> {
        if vals.iter().all(|v| v.is_some()) {
            Some(vals.iter().map(|v| v.unwrap()).sum())
        } else {
            None
        }
    }
    let holiday = {
        let direct = sum_or_null(&legs.iter().map(|l| l.holiday).collect::<Vec<_>>());
        if direct.is_some() {
            direct
        } else if vc != VehicleClass::Light && vc != VehicleClass::Ordinary {
            None
        } else {
            sum_or_null(
                &legs
                    .iter()
                    .map(|l| l.holiday.or(l.etc))
                    .collect::<Vec<_>>(),
            )
        }
    };
    FareSet {
        normal: sum_or_null(&legs.iter().map(|l| l.normal).collect::<Vec<_>>()),
        etc: sum_or_null(&legs.iter().map(|l| l.etc).collect::<Vec<_>>()),
        midnight: sum_or_null(
            &legs
                .iter()
                .map(|l| l.midnight.or(l.etc))
                .collect::<Vec<_>>(),
        ),
        holiday,
    }
}

fn zone_of_hop(from: &str, to: &str) -> Option<&'static str> {
    const SAPPORO: &[(&str, &str)] = &[
        ("DOO-23", "DOO-39"),
        ("DOO-39", "DOO-40"),
        ("DOO-40", "DOO-24"),
        ("DOO-23", "DOO-24"),
        ("DOO-24", "SAPPORO_OTARU-01"),
        ("SAPPORO_OTARU-06", "SAPPORO_OTARU-07"),
        ("SAPPORO_OTARU-07", "SAPPORO_OTARU-08"),
        ("SAPPORO_OTARU-08", "SAPPORO_OTARU-09"),
        ("SAPPORO_OTARU-09", "SAPPORO_OTARU-01"),
    ];
    for (a, b) in SAPPORO {
        if (from == *a && to == *b) || (from == *b && to == *a) {
            return Some("sapporo");
        }
    }
    if (from == "TWN-KYUSHU_MINAMI-32" && to == "SUPP-FREE19-081")
        || (from == "SUPP-FREE19-081" && to == "TWN-KYUSHU_MINAMI-32")
    {
        return Some("nobeoka");
    }
    if (from == "SUPP-J33-30" && to == "FUKAGAWA_RUMOI-01")
        || (from == "FUKAGAWA_RUMOI-01" && to == "SUPP-J33-30")
    {
        return Some("fukagawa");
    }
    None
}

fn zone_fare_pair(zone: &str) -> Option<(&'static str, &'static str)> {
    match zone {
        "sapporo" => Some(("DOO-23", "SAPPORO_OTARU-01")),
        "nobeoka" => Some(("TWN-KYUSHU_MINAMI-32", "TWN-KYUSHU_MINAMI-44")),
        _ => None,
    }
}

fn matrix_corrected_steps(
    steps: &[Step],
    from: &str,
    to: &str,
    matrix: Option<&MatrixData>,
) -> Vec<Step> {
    let matrix = match matrix {
        Some(m) => m,
        None => return steps.to_vec(),
    };
    let total_km: f64 = steps.iter().map(|s| s.km).sum();
    if total_km <= 0.0 {
        return steps.to_vec();
    }
    let key = if from < to {
        format!("{from}\0{to}")
    } else {
        format!("{to}\0{from}")
    };
    let corrected = match matrix.pairs.get(&key) {
        Some(c) => *c,
        None => return steps.to_vec(),
    };
    if corrected <= 0.0 || (corrected - total_km).abs() < 0.001 {
        return steps.to_vec();
    }
    let f = corrected / total_km;
    steps
        .iter()
        .map(|s| Step {
            km: s.km * f,
            ..s.clone()
        })
        .collect()
}

const TERMINAL_DAINI_KEIHAN: f64 = 250.0;

#[derive(Clone)]
struct Atom {
    kind: AtomKind,
    route: String,
    from: String,
    to: String,
    segs: Vec<Segment>,
    zone: Option<&'static str>,
    subs: Option<Vec<Atom>>,
}

#[derive(Clone, Copy, PartialEq)]
enum AtomKind {
    Zone,
    Section,
}

enum Unit {
    Atom(Atom),
    Pool(Vec<Segment>),
}

pub fn composed_route_fare(
    store: &Store,
    graph: &Graph,
    path: &[String],
    steps: &[Step],
    vc: VehicleClass,
) -> FareSet {
    // 鶴岡国道7号経由は降りて乗り直し＝料金区間の分割（TSと同一）。
    let sub_paths = split_path_at_route7(path);
    if sub_paths.len() > 1 {
        let legs: Vec<FareSet> = sub_paths
            .iter()
            .map(|sub| {
                composed_route_fare(store, graph, sub, &graph.path_steps(sub), vc)
            })
            .collect();
        return sum_split_fare_sets(&legs, vc);
    }
    if overlaps_triton(steps) || overlaps_fixed(steps) || overlaps_iwakuni(steps) {
        return route_fare(steps, vc, TERMINAL);
    }
    let priced: Vec<&Step> = steps.iter().filter(|s| s.km > 0.0).collect();
    let terminal = if !priced.is_empty()
        && priced.iter().all(|s| &*s.route == "DAINI_KEIHAN")
    {
        TERMINAL_DAINI_KEIHAN
    } else {
        TERMINAL
    };

    let mut units: Vec<Unit> = Vec::new();
    let mut cur: Option<Atom> = None;
    fn flush(units: &mut Vec<Unit>, cur: &mut Option<Atom>) {
        if let Some(atom) = cur.take() {
            units.push(Unit::Atom(atom));
        }
    }
    fn push_pool(units: &mut Vec<Unit>, segs: &[Segment]) {
        match units.last_mut() {
            Some(Unit::Pool(existing)) => existing.extend_from_slice(segs),
            _ => units.push(Unit::Pool(segs.to_vec())),
        }
    }
    for hop in graph.path_hops(path) {
        let hop_zone = zone_of_hop(&hop.from, &hop.to);
        if let Some(zone) = hop_zone {
            let extend = matches!(&cur, Some(c) if c.kind == AtomKind::Zone && c.zone == Some(zone));
            if extend {
                let c = cur.as_mut().unwrap();
                c.to = hop.to.clone();
                c.segs.extend_from_slice(&hop.segs);
            } else {
                flush(&mut units, &mut cur);
                cur = Some(Atom {
                    kind: AtomKind::Zone,
                    route: String::new(),
                    from: hop.from.clone(),
                    to: hop.to.clone(),
                    segs: hop.segs.clone(),
                    zone: Some(zone),
                    subs: None,
                });
            }
        } else if SECTION_FARE_ROUTES.contains(&&*hop.route) {
            let extend = matches!(&cur, Some(c) if c.kind == AtomKind::Section && c.route == &*hop.route);
            if extend {
                let c = cur.as_mut().unwrap();
                c.to = hop.to.clone();
                c.segs.extend_from_slice(&hop.segs);
            } else {
                flush(&mut units, &mut cur);
                cur = Some(Atom {
                    kind: AtomKind::Section,
                    route: hop.route.to_string(),
                    from: hop.from.clone(),
                    to: hop.to.clone(),
                    segs: hop.segs.clone(),
                    zone: None,
                    subs: None,
                });
            }
        } else {
            flush(&mut units, &mut cur);
            push_pool(&mut units, &hop.segs);
        }
    }
    flush(&mut units, &mut cur);

    // FIX23: 0km ギャップで分断された同一路線 section atom の結合
    let mut merged_units: Vec<Unit> = Vec::new();
    for u in units {
        let mut consumed = false;
        if let Unit::Atom(atom) = &u {
            if atom.kind == AtomKind::Section {
                let n = merged_units.len();
                if n >= 2 {
                    let mergeable = match (&merged_units[n - 1], &merged_units[n - 2]) {
                        (Unit::Pool(gap), Unit::Atom(prev)) => {
                            gap.iter().all(|s| s.km == 0.0)
                                && prev.kind == AtomKind::Section
                                && prev.route == atom.route
                        }
                        _ => false,
                    };
                    if mergeable {
                        let gap = match merged_units.remove(n - 1) {
                            Unit::Pool(g) => g,
                            _ => unreachable!(),
                        };
                        let prev = match merged_units.remove(n - 2) {
                            Unit::Atom(a) => a,
                            _ => unreachable!(),
                        };
                        let mut segs = prev.segs.clone();
                        segs.extend_from_slice(&gap);
                        segs.extend_from_slice(&atom.segs);
                        let mut subs = prev.subs.clone().unwrap_or_else(|| vec![prev.clone()]);
                        subs.push(atom.clone());
                        merged_units.push(Unit::Atom(Atom {
                            kind: AtomKind::Section,
                            route: atom.route.clone(),
                            from: prev.from.clone(),
                            to: atom.to.clone(),
                            segs,
                            zone: None,
                            subs: Some(subs),
                        }));
                        consumed = true;
                    }
                }
            }
        }
        if !consumed {
            merged_units.push(u);
        }
    }

    let mut atoms: Vec<Atom> = Vec::new();
    let mut base_pool: Vec<Segment> = Vec::new();
    for u in merged_units {
        match u {
            Unit::Atom(a) => atoms.push(a),
            Unit::Pool(segs) => base_pool.extend_from_slice(&segs),
        }
    }
    if atoms.len() == 1 && atoms[0].kind == AtomKind::Zone && atoms[0].zone == Some("fukagawa") {
        // 深川均一区間だけの経路は分割モデルで評価する
        // (深夜・休日は合計額×0.7。atom 合成の別丸めでは公表ペアとずれる)。
        return route_fare(steps, vc, TERMINAL);
    }
    if atoms.is_empty() {
        return route_fare(
            &matrix_corrected_steps(
                steps,
                &path[0],
                &path[path.len() - 1],
                store.meta.matrix.as_ref(),
            ),
            vc,
            terminal,
        );
    }

    #[derive(Clone, Copy)]
    struct Covered {
        n: Option<f64>,
        e: Option<f64>,
        m: Option<f64>,
        h: Option<f64>,
    }
    // finalAtoms と prefetched（index 対応）
    let mut final_atoms: Vec<Atom> = Vec::new();
    let mut prefetched: Vec<Option<PairFare>> = Vec::new();
    for atom in atoms {
        if atom.kind == AtomKind::Section && atom.subs.is_some() {
            let pair = store.pairs.get(&atom.from, &atom.to, vc);
            if let Some(p) = pair {
                if p.n.is_some() || p.e.is_some() {
                    final_atoms.push(atom);
                    prefetched.push(Some(p));
                    continue;
                }
            }
            for sub in atom.subs.clone().unwrap() {
                final_atoms.push(sub);
                prefetched.push(None);
            }
        } else {
            final_atoms.push(atom);
            prefetched.push(None);
        }
    }
    let mut covered: Vec<Option<Covered>> = vec![None; final_atoms.len()];
    let mut zone_fares: HashMap<&'static str, Option<PairFare>> = HashMap::new();
    for (i, atom) in final_atoms.iter().enumerate() {
        if atom.kind == AtomKind::Zone && atom.zone == Some("fukagawa") {
            // 深川均一料金はコード表 (fixed.rs)。連続通過分はホップ数だけ加算。
            let flat = FUKAGAWA_FLAT[vc.idx()] * atom.segs.len().max(1) as f64;
            covered[i] = Some(Covered {
                n: Some(flat),
                e: Some(flat),
                m: Some(round10(flat * 0.7)),
                h: if vc == VehicleClass::Light || vc == VehicleClass::Ordinary {
                    Some(round10(flat * 0.7))
                } else {
                    None
                },
            });
            continue;
        }
        let pair: Option<PairFare> = if prefetched[i].is_some() {
            prefetched[i]
        } else if atom.kind == AtomKind::Zone {
            let zone = atom.zone.unwrap_or("sapporo");
            let entry = zone_fares.entry(zone).or_insert_with(|| {
                zone_fare_pair(zone).and_then(|zp| {
                    store
                        .pairs
                        .get(zp.0, zp.1, vc)
                        .or_else(|| store.pairs.get(zp.1, zp.0, vc))
                })
            });
            *entry
        } else {
            store.pairs.get(&atom.from, &atom.to, vc)
        };
        let pair = match pair {
            Some(p) if p.n.is_some() || p.e.is_some() => p,
            _ => continue,
        };
        covered[i] = Some(Covered {
            n: pair.n,
            e: pair.e,
            m: pair.m.or(pair.e),
            h: pair.h.or(pair.e),
        });
    }
    if covered.iter().all(|c| c.is_none()) {
        return route_fare(
            &matrix_corrected_steps(
                steps,
                &path[0],
                &path[path.len() - 1],
                store.meta.matrix.as_ref(),
            ),
            vc,
            terminal,
        );
    }

    let mut out = FareSet::default();
    for slot in 0..4 {
        let mut fixed_sum = 0.0;
        let mut pool: Vec<Segment> = base_pool.clone();
        for (i, atom) in final_atoms.iter().enumerate() {
            let cov_val = covered[i].and_then(|cov| match slot {
                0 => cov.n,
                1 => cov.e,
                2 => cov.m,
                _ => cov.h,
            });
            match cov_val {
                Some(v) => fixed_sum += v,
                None => pool.extend_from_slice(&atom.segs),
            }
        }
        let value: Option<f64> = if pool.is_empty() {
            Some(fixed_sum)
        } else if slot == 0 || slot == 1 {
            let pool_km: f64 = pool.iter().map(|s| s.km).sum();
            if pool_km <= 0.0 {
                Some(fixed_sum)
            } else {
                let raw = formula_fare_raw(&pool, vc, terminal);
                Some(round_final(fixed_sum + if slot == 0 { raw.0 } else { raw.1 }))
            }
        } else {
            let f = formula_fare(&pool, vc, terminal);
            let fv = if slot == 2 { f.midnight } else { f.holiday };
            fv.map(|v| fixed_sum + v)
        };
        match slot {
            0 => out.normal = value,
            1 => out.etc = value,
            2 => out.midnight = value,
            _ => out.holiday = value,
        }
    }
    out
}

// breakdown（内訳）の不変条件（2026-12-21 .63 全数走査の異常対応、TS 同一）:
//   - 回答あり（自ペア除く）は breakdown 非空
//     （published/flat/ETC制限で空にしない。通過 steps から合成する）
//   - fare_share 合計 = 基準料金（normal、無ければ etc/midnight/holiday）
//   - route_name は名称表（route_names）で解決し、内部IDを出さない
//   - company_id は路線（ネットワーク）の正規会社
//     （leg 起点ノードの会社を流用しない）
//   - 同一 route_id は1行に集約する（km/fare_share 合算、順序は初出位置）
// fare_share は按分推定であり、料金そのもの（fares）は一切変えない。

/// route_name の解決: 名称表 -> nodes/fixed の名称 -> 「有料道路」。
/// 内部IDをそのまま表示名にしない（表に無い route_id は route-names.ts /
/// route_names.rs へ公式名称を追加するのが本筋で、最後の砦は汎用名）。
fn route_name_for(store: &Store, route_id: &str) -> String {
    if let Some(name) = crate::route_names::route_name(route_id) {
        return name.to_string();
    }
    store
        .route_info
        .name_by_route
        .get(route_id)
        .cloned()
        .unwrap_or_else(|| "有料道路".to_string())
}

/// company_id の解決: 路線（ネットワーク）の正規会社。解決できない
/// 場合のみ端点ノードの会社へフォールバックする。
fn company_for_route(store: &Store, route_id: &str, fallback_node_id: Option<&str>) -> String {
    if let Some(c) = store.route_info.company_by_route.get(route_id) {
        return c.clone();
    }
    fallback_node_id
        .and_then(|id| store.meta.node_by_id.get(id))
        .map(|&i| store.meta.nodes[i].company.clone())
        .unwrap_or_default()
}

fn breakdown_row(
    store: &Store,
    route_id: &str,
    km: f64,
    fare_share: f64,
    fallback_node_id: Option<&str>,
) -> BreakdownRow {
    BreakdownRow {
        route_id: route_id.to_string(),
        route_name: route_name_for(store, route_id),
        company_id: company_for_route(store, route_id, fallback_node_id),
        km: js_round(km * 10.0) / 10.0,
        fare_share,
    }
}

/// steps（通過セグメント）から内訳を合成する。fare は基準料金
/// （通常は normal、ETC のみの回答では etc）で、fare_share は
/// V（Σkm×単価）比の按分推定。合計は fare に一致させる。
fn build_breakdown(
    store: &Store,
    steps: &[Step],
    fare: f64,
    vc: VehicleClass,
) -> Vec<BreakdownRow> {
    let mut by_route: IndexMap<String, (f64, f64)> = IndexMap::new();
    for s in steps {
        // 路線名なし step（同一施設リンク等）は表示行にしない。
        // 料金配分は残りの行へ按分される。
        if s.route.is_empty() {
            continue;
        }
        let cur = by_route.entry(s.route.to_string()).or_insert((0.0, 0.0));
        cur.0 += s.km;
        cur.1 += s.km * rate(s.cls, vc, false);
    }
    let total_v: f64 = by_route.values().map(|r| r.1).sum();
    let mut rows: Vec<(BreakdownRow, f64)> = by_route
        .iter()
        .map(|(route_id, r)| {
            (
                breakdown_row(
                    store,
                    route_id,
                    r.0,
                    if total_v > 0.0 {
                        round10(fare * r.1 / total_v)
                    } else {
                        0.0
                    },
                    None,
                ),
                r.1,
            )
        })
        .collect();
    if rows.is_empty() {
        return Vec::new();
    }
    if total_v > 0.0 {
        // 端数は最大シェアに寄せて合計を基準料金に一致させる
        let diff = fare - rows.iter().map(|(r, _)| r.fare_share).sum::<f64>();
        if diff != 0.0 {
            let mut max_idx = 0usize;
            for i in 1..rows.len() {
                if rows[i].1 > rows[max_idx].1 {
                    max_idx = i;
                }
            }
            rows[max_idx].0.fare_share += diff;
        }
    } else {
        // 距離0の step のみ（定額区間等）で按分根拠が無い場合は、
        // 全額を先頭行に寄せて合計を基準料金に一致させる。
        rows[0].0.fare_share = fare;
    }
    rows.into_iter().map(|(r, _)| r).collect()
}

/// 両端が属する共有ネットワーク（定額/ペア料金）のID。
/// steps が無い区間の内訳行をネットワーク単位で作るために使う。
/// 複数候補では端点路線と一致するもの、次に構成ノードの少ない
/// （特異な）ものを優先する。
fn shared_network_id(store: &Store, from: &str, to: &str) -> Option<String> {
    let fixed = store.meta.fixed.as_ref()?;
    let info = &store.route_info;
    let mut candidates: Vec<(String, usize)> = Vec::new();
    if let Some(net_from) = fixed.node_network.get(from) {
        if fixed.node_network.get(to) == Some(net_from) {
            candidates.push((net_from.clone(), 0));
        }
    }
    let nets_to: HashSet<&str> = info
        .pair_nets_by_node
        .get(to)
        .map(|v| v.iter().map(|s| s.as_str()).collect())
        .unwrap_or_default();
    if let Some(nets_from) = info.pair_nets_by_node.get(from) {
        for net in nets_from {
            if nets_to.contains(net.as_str()) {
                candidates.push((
                    net.clone(),
                    info.pair_net_size.get(net).copied().unwrap_or(0),
                ));
            }
        }
    }
    if candidates.is_empty() {
        return None;
    }
    let route_of = |id: &str| {
        store
            .meta
            .node_by_id
            .get(id)
            .map(|&i| store.meta.nodes[i].route.as_str())
    };
    let route_from = route_of(from);
    let route_to = route_of(to);
    let rank = |id: &str| {
        if Some(id) == route_from || Some(id) == route_to {
            0
        } else {
            1
        }
    };
    candidates.sort_by(|x, y| {
        rank(&x.0)
            .cmp(&rank(&y.0))
            .then(x.1.cmp(&y.1))
            .then(x.0.cmp(&y.0))
    });
    Some(candidates.into_iter().next().unwrap().0)
}

/// 1区間（leg / 公表ペア / 定額区間）の内訳行を作る。
/// steps があれば steps から合成し、無ければ共有ネットワーク行、
/// それも無ければ両端路線の行で代表させる。どの経路でも
/// fare_share 合計は fare に一致する。按分根拠が無い場合
/// （両端が別路線で steps・共有ネットとも無い）のみ両端路線へ
/// 均等配分する推定になる。
fn breakdown_for_leg(
    store: &Store,
    graph: Option<&Graph>,
    from: &str,
    to: &str,
    fare: f64,
    dist_km: f64,
    vc: VehicleClass,
    steps: Option<&[Step]>,
) -> Vec<BreakdownRow> {
    let net = shared_network_id(store, from, to);
    // 共有ネットワークが端点路線そのもの（BANTAN・DEJIMA・
    // NIKKO_UTSUNOMIYA 等のペア料金ネットワーク）の場合、料金は
    // そのネットワークの公表料金であり、最短路 steps（接続先の他路線を
    // 経由するグラフ経路）へ帰属させると誤表示になるため
    // ネットワーク行を優先する。接続点ノード同士が偶然同じネットに
    // 属するだけの場合は steps を優先する。
    if let Some(net) = &net {
        if net == &node_ref(store, graph, from).1 || net == &node_ref(store, graph, to).1 {
            return vec![breakdown_row(store, net, dist_km, fare, Some(from))];
        }
    }
    if let Some(steps) = steps {
        if !steps.is_empty() {
            let rows = build_breakdown(store, steps, fare, vc);
            if !rows.is_empty() {
                return rows;
            }
        }
    }
    if let Some(net) = &net {
        return vec![breakdown_row(store, net, dist_km, fare, Some(from))];
    }
    let mut routes: Vec<String> = Vec::new();
    for id in [from, to] {
        let r = node_ref(store, graph, id).1;
        if !r.is_empty() && !routes.contains(&r) {
            routes.push(r);
        }
    }
    if routes.len() == 1 {
        return vec![breakdown_row(store, &routes[0], dist_km, fare, Some(from))];
    }
    if routes.len() == 2 {
        let share1 = round10(fare / 2.0);
        let km1 = (js_round(dist_km * 5.0) / 10.0).max(0.1);
        return vec![
            breakdown_row(store, &routes[0], km1, share1, Some(from)),
            breakdown_row(
                store,
                &routes[1],
                (dist_km - km1).max(0.1),
                fare - share1,
                Some(to),
            ),
        ];
    }
    // 両端とも路線不明（データ欠落時の最後の砦）。表示名は汎用名になる。
    vec![breakdown_row(store, "TOLL_ROAD", dist_km, fare, Some(from))]
}

/// 同一 route_id の行を集約する（km/fare_share 合算、順序は初出位置）。
/// leg ごとに build_breakdown するため同一路線が複数行に割れる問題の是正。
fn aggregate_breakdown(rows: Vec<BreakdownRow>) -> Vec<BreakdownRow> {
    let mut out: Vec<BreakdownRow> = Vec::new();
    let mut index_by_id: HashMap<String, usize> = HashMap::new();
    for row in rows {
        if let Some(&i) = index_by_id.get(&row.route_id) {
            out[i].km = js_round((out[i].km + row.km) * 10.0) / 10.0;
            out[i].fare_share += row.fare_share;
        } else {
            index_by_id.insert(row.route_id.clone(), out.len());
            out.push(row);
        }
    }
    out
}

/// fare_share 合計を基準料金に一致させる最終ガード。
/// 構築側（build_breakdown / breakdown_for_leg / leg 合算）で一致させるのが
/// 本筋で、ここは ETC 制限で normal を抑制した場合の etc 基準への
/// 比例再配分と、万一 leg 行が欠けた場合の合計不変条件の担保に使う。
/// 合計が既に一致していれば行には一切触れない。
fn reconcile_breakdown(mut rows: Vec<BreakdownRow>, basis: Option<f64>) -> Vec<BreakdownRow> {
    let basis = match basis {
        Some(b) if !rows.is_empty() => b,
        _ => return rows,
    };
    let sum: f64 = rows.iter().map(|r| r.fare_share).sum();
    if sum == basis {
        return rows;
    }
    if basis > 0.0 && sum > 0.0 {
        for r in &mut rows {
            r.fare_share = round10(r.fare_share * basis / sum);
        }
        let diff = basis - rows.iter().map(|r| r.fare_share).sum::<f64>();
        if diff != 0.0 {
            let mut max_idx = 0usize;
            for i in 1..rows.len() {
                if rows[i].fare_share > rows[max_idx].fare_share {
                    max_idx = i;
                }
            }
            rows[max_idx].fare_share += diff;
        }
    } else if basis > 0.0 {
        // 全行 fare_share=0（無料区間行のみ等）: 最大 km の行に全額を寄せる
        let mut max_idx = 0usize;
        for i in 1..rows.len() {
            if rows[i].km > rows[max_idx].km {
                max_idx = i;
            }
        }
        rows[max_idx].fare_share = basis;
    } else {
        for r in &mut rows {
            r.fare_share = 0.0;
        }
    }
    rows
}

#[derive(Clone)]
pub struct LegResult {
    pub fares: FareSet,
    pub dist: f64,
    pub path: Vec<String>,
    pub steps: Vec<Step>,
    /// leg 始点路線上の進入符号 / 終点路線上の退出符号
    /// （2026-12-27 方向判定修正。合成 leg の内部接近方向を保持し、
    /// 端点判定と中間折り返し検出に使う。fill_leg_signs で埋める）
    pub entry_sign: Option<i64>,
    pub exit_sign: Option<i64>,
    /// 方向違反回避の禁止辺・制限準拠最短路で生成した救済候補か。
    /// 直接OD legでは合成・チェーン段の候補と比較してから採用する
    /// （救済候補が通常段を押しのけて値上げ・無回答化する型の防止）。
    pub rescue: bool,
}

/// 方向判定（FIX69 代替経路フォールバックを 2026-12-27 に改訂）。
/// 旧規則は「同路線ノードが経路に無ければ可」（fallthrough）と
/// peer 符号優先で、合成 leg の跳躍先が許可方向と逆でも素通りし、
/// 方向違反候補を返して事後判定で全体を無回答化していた
/// （72f 全OD不合格・公式照合36件の原因分類）。
/// 新規則は下記 DirVerdict の3値判定を候補選択時点で常時適用し、
/// 違反候補だけを除外して次善を探索する。fallback=true は
/// mate 剪定の緩和など探索範囲の拡大を意味し、方向フィルタの
/// 有無ではない。fallback は関数引数で明示的に threading する。
/// peer 符号（FIX70 の85件対策）は強い証拠が無い場合の次順位
/// として残す。
fn node_meta<'a>(store: &'a Store, id: &str) -> Option<&'a NodeMeta> {
    store.meta.node_by_id.get(id).map(|&i| &store.meta.nodes[i])
}

fn ord_sign_of(store: &Store, a_id: &str, b_id: &str) -> Option<i64> {
    let a = node_meta(store, a_id)?;
    let b = node_meta(store, b_id)?;
    if a.route.is_empty()
        || a.route != b.route
        || a.ord_group.as_deref().unwrap_or("") != b.ord_group.as_deref().unwrap_or("")
    {
        return None;
    }
    let d = b.ord? - a.ord?;
    Some(if d > 0.0 { 1 } else if d < 0.0 { -1 } else { 0 })
}

/// 弱い証拠の符号。端点から同路線・同 ord_group が連続する間だけ
/// 走査し、最初の非ゼロ ord 符号を返す（チェッカーv2の contiguous
/// 原則と同一）。別路線・別groupで打ち切り、経路後方の再進入
/// ノードは見ない。ループして許可側から接近する正当経路を
/// 再進入符号で誤判定しないため。同路線・同groupで符号が決まら
/// ないノード（同ord双子・ord欠落）は連続を切らず次を見る。
fn contiguous_weak_sign(
    store: &Store,
    endpoint: &str,
    path: &[String],
    entry: bool,
) -> Option<i64> {
    let em = node_meta(store, endpoint)?;
    if em.route.is_empty() || path.len() < 2 {
        return None;
    }
    let group = em.ord_group.as_deref().unwrap_or("");
    let seq: Vec<&String> = if entry {
        path.iter().skip(1).collect()
    } else {
        path[..path.len() - 1].iter().rev().collect()
    };
    for id in seq {
        let m = node_meta(store, id)?;
        if m.route != em.route || m.ord_group.as_deref().unwrap_or("") != group {
            break;
        }
        let sign = if entry {
            ord_sign_of(store, endpoint, id)
        } else {
            ord_sign_of(store, id, endpoint)
        };
        if let Some(sign) = sign {
            if sign != 0 {
                return Some(sign);
            }
        }
    }
    None
}

/// 弱い証拠の符号（フラグで連続限定/全経路走査を切替）。
fn weak_sign(store: &Store, endpoint: &str, path: &[String], entry: bool) -> Option<i64> {
    if crate::flags::flags().weakscan_contiguous {
        return contiguous_weak_sign(store, endpoint, path, entry);
    }
    if entry {
        for id in path.iter().skip(1) {
            if let Some(sign) = ord_sign_of(store, endpoint, id) {
                if sign != 0 { return Some(sign); }
            }
        }
    } else {
        let upto = path.len().saturating_sub(1);
        for id in path[..upto].iter().rev() {
            if let Some(sign) = ord_sign_of(store, id, endpoint) {
                if sign != 0 { return Some(sign); }
            }
        }
    }
    None
}

/// 弱い証拠の符号（全経路走査、weakscan_contiguous OFF 相当）。
fn full_weak_sign(store: &Store, endpoint: &str, path: &[String], entry: bool) -> Option<i64> {
    if entry {
        for id in path.iter().skip(1) {
            if let Some(sign) = ord_sign_of(store, endpoint, id) {
                if sign != 0 {
                    return Some(sign);
                }
            }
        }
    } else {
        let upto = path.len().saturating_sub(1);
        for id in path[..upto].iter().rev() {
            if let Some(sign) = ord_sign_of(store, id, endpoint) {
                if sign != 0 {
                    return Some(sign);
                }
            }
        }
    }
    None
}

/// 弱スキャン連続限定で復活した候補か。端点判定が連続限定では
/// Unknown（強い証拠・peer・連続区間の弱い証拠のいずれでも
/// 決まらない）で、全経路走査の弱い証拠では Violation になる
/// 場合に true。連続限定以前は方向違反として落ちていた候補で、
/// F新規回答32件型（大回り4件を含む）はこの形。強い証拠等で
/// Ok と決まる既存合法回答は対象外。
fn revived_by_weakscan(
    store: &Store,
    graph: Option<&Graph>,
    from: &str,
    to: &str,
    path: &[String],
    vc: Option<VehicleClass>,
) -> bool {
    let entry_revived = match node_meta(store, from).and_then(|m| m.entry_dir) {
        Some(dir) => {
            entry_verdict(store, graph, from, path, Some(to), vc) == DirVerdict::Unknown
                && full_weak_sign(store, from, path, true)
                    .map(|sign| sign as f64 != dir)
                    .unwrap_or(false)
        }
        None => false,
    };
    let exit_revived = match node_meta(store, to).and_then(|m| m.exit_dir) {
        Some(dir) => {
            exit_verdict(store, graph, to, path, Some(from), vc) == DirVerdict::Unknown
                && full_weak_sign(store, to, path, false)
                    .map(|sign| sign as f64 != dir)
                    .unwrap_or(false)
        }
        None => false,
    };
    entry_revived || exit_revived
}

/// detour_guard_revived の対象候補か（復活候補かつ距離比2倍以上
/// かつ直線との差50km以上）。基準の根拠は最終ガード側のコメント参照。
fn is_revived_detour(
    store: &Store,
    graph: Option<&Graph>,
    from: &str,
    to: &str,
    body: &FareBody,
    vc: Option<VehicleClass>,
) -> bool {
    if !crate::flags::flags().detour_guard_revived {
        return false;
    }
    let straight = straight_dist_km(store, from, to);
    let dist = body.distance_km.unwrap_or(0.0);
    straight > 0.0
        && dist >= straight * 2.0
        && dist - straight >= 50.0
        && revived_by_weakscan(
            store,
            graph,
            from,
            to,
            &body
                .passed
                .iter()
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>(),
            vc,
        )
}

/// peer 符号で入口方向が確定する場合は Some(可否)、経路符号を
/// 見る必要がある場合は None。entry_dir が無ければ Some(true)。
fn entry_peer_decision(
    store: &Store,
    graph: Option<&Graph>,
    from_id: &str,
    peer: Option<&str>,
) -> Option<bool> {
    let dir = match node_meta(store, from_id).and_then(|m| m.entry_dir) {
        Some(d) => d,
        None => return Some(true),
    };
    if let Some(peer) = peer {
        if let Some(sign) = ord_sign_of(store, from_id, peer) {
            if sign != 0 {
                return Some(sign as f64 == dir);
            }
        }
    }
    None
}

/// peer 符号で出口方向が確定する場合は Some(可否)、経路符号を
/// 見る必要がある場合は None。exit_dir が無ければ Some(true)。
fn exit_peer_decision(
    store: &Store,
    graph: Option<&Graph>,
    to_id: &str,
    peer: Option<&str>,
) -> Option<bool> {
    let dir = match node_meta(store, to_id).and_then(|m| m.exit_dir) {
        Some(d) => d,
        None => return Some(true),
    };
    if let Some(peer) = peer {
        if let Some(sign) = ord_sign_of(store, peer, to_id) {
            if sign != 0 {
                return Some(sign as f64 == dir);
            }
        }
    }
    None
}

/// 方向判定の3値（2026-12-27 方向判定修正）。
/// 従来は同路線ノードが経路に無いと無条件で「可」（fallthrough）と
/// なり、合成 leg の跳躍先が許可方向と逆でも素通りした
/// （からと東→伊川谷、佐原香取→外環三郷西等）。
/// 新判定は証拠の強さ順に符号を決める:
///   1. 強い証拠: 最初/最後の hop 先ノードの路線上の位置
///      （同路線 ord / ポータル相手の ord / グラフ辺 route からの
///      所属推定 / 路線ポリラインへの座標射影（距離6km以内））
///   2. peer 符号（同一路線 OD。FIX70 の85件対策として残すが、
///      強い証拠が逆を示す場合はそちらを優先する）
///   3. 弱い証拠: 経路中の最初/最後の同路線ノードの符号
/// どれでも決まらなければ Unknown（「可」ではない）。
/// 最終採用で Unknown を落とすと正当な回答を大量に落とすため
/// （サンプル実測: 正当16件・旧クリーン27件に Unknown が残る）、
/// Unknown は採用するが、Violation は候補段階で除外して次善を
/// 探索する。
/// 2026-12-29: endpoint_is_spur（同路線隣接が全て禁止側なら
/// 方向証拠を全層抑制する支線型一般則）は廃止した。正当な
/// ハーフIC（みえ朝日・相模湖東・喬木等）を誤判定して禁止方向
/// 回答を通していたため。免除が要る場合は推論でなくデータ側の
/// 明示（ord・blocked・辺チェーン化等）でのみ扱う。未確認を減らすにはデータ生成側のノード×路線
/// 位置表が要る（エンジン側補完は上記1の範囲）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DirVerdict {
    Ok,
    Violation,
    Unknown,
}

fn sign_i64(x: f64) -> i64 {
    if x > 0.0 {
        1
    } else if x < 0.0 {
        -1
    } else {
        0
    }
}

/// ノード x の路線 (route, ord_group) 上の位置推定。
/// 戻り値は (位置, 射影距離km)。同路線・ポータル・辺所属は
/// 距離0（強い証拠）、座標射影は路線ポリラインまでの距離。
/// exclude は端点自身（ポータル相手が端点そのものの場合は
/// 位置が端点と一致して符号が決まらないため使わない）。
fn hash_str_parts(parts: &[&str], extra: u64) -> u64 {
    use std::hash::Hasher;
    let mut h = FxHasher::default();
    h.write_u64(extra);
    for p in parts {
        h.write(p.as_bytes());
        h.write_u8(0xff);
    }
    h.finish()
}

fn route_position(
    store: &Store,
    graph: Option<&Graph>,
    x: &str,
    route: &str,
    group: &str,
    exclude: &str,
) -> Option<(f64, f64)> {
    // 方向判定は候補探索の中で繰り返し呼ばれるためメモ化する
    // （射影は路線ノード列の走査）。キーはデータ版を含む。
    use std::cell::RefCell;
    thread_local! {
        // キーはハッシュ化し、格納キーとの照合で正しさを保つ
        // （ヒット時の String 複製を避ける。衝突時は再計算して置換）。
        static POS_CACHE: RefCell<HashMap<u64, (String, Option<u64>, String, String, String, String, Option<(f64, f64)>), FxBuildHasher>> =
            RefCell::new(HashMap::default());
    }
    let gid = graph.map(|g| g.graph_id());
    let h = hash_str_parts(
        &[&store.meta.data_version, x, route, group, exclude],
        gid.unwrap_or(u64::MAX),
    );
    if let Some(hit) = POS_CACHE.with(|c| {
        c.borrow().get(&h).and_then(|e| {
            if e.0 == store.meta.data_version
                && e.1 == gid
                && e.2 == x
                && e.3 == route
                && e.4 == group
                && e.5 == exclude
            {
                Some(e.6)
            } else {
                None
            }
        })
    }) {
        return hit;
    }
    let result = route_position_uncached(store, graph, x, route, group, exclude);
    POS_CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        if cache.len() >= 300_000 {
            cache.clear();
        }
        cache.insert(
            h,
            (
                store.meta.data_version.clone(),
                gid,
                x.to_string(),
                route.to_string(),
                group.to_string(),
                exclude.to_string(),
                result,
            ),
        );
    });
    result
}

fn route_position_uncached(
    store: &Store,
    graph: Option<&Graph>,
    x: &str,
    route: &str,
    group: &str,
    exclude: &str,
) -> Option<(f64, f64)> {
    let xm = node_meta(store, x)?;
    // FIX80: 生成側のノード×路線位置表（強い証拠のみ収録済み）。
    // JCT・双子ノードが接続する他路線上の位置を射影より優先する。
    // ただし位置が端点自身の ord と一致する場合（端点のポータル
    // 双子等）は符号が決まらないため証拠にせず、射影等の
    // 次の証拠に落とす（佐原香取→外環三郷西で STN-060 の
    // GAIKAN 位置=端点 ord が禁止側判定を塞いだ実測による）。
    // フラグ route_positions OFF 時は位置表を使わない。
    if crate::flags::flags().route_positions {
        if let Some(pos) = store.meta.route_positions_exact.get(&(
            x.to_string(),
            route.to_string(),
            group.to_string(),
        )) {
            let endpoint_ord = node_meta(store, exclude).and_then(|m| m.ord);
            if endpoint_ord.map(|o| o != *pos).unwrap_or(true) {
                return Some((*pos, 0.0));
            }
        }
    }
    if xm.route == route && xm.ord_group.as_deref().unwrap_or("") == group {
        if let Some(ord) = xm.ord {
            return Some((ord, 0.0));
        }
    }
    if let Some(peers) = store.statics.portal_adj.get(x) {
        for p in peers {
            if p == exclude {
                continue;
            }
            if let Some(pm) = node_meta(store, p) {
                if pm.route == route && pm.ord_group.as_deref().unwrap_or("") == group {
                    if let Some(ord) = pm.ord {
                        return Some((ord, 0.0));
                    }
                }
            }
        }
    }
    if let Some(g) = graph {
        if let Some(entries) = g.adj.get(x) {
            let mut ords: Vec<f64> = Vec::new();
            for e in entries {
                if e.route.as_ref() == route {
                    if let Some(tm) = node_meta(store, &e.to) {
                        if tm.route == route
                            && tm.ord_group.as_deref().unwrap_or("") == group
                        {
                            if let Some(ord) = tm.ord {
                                ords.push(ord);
                            }
                        }
                    }
                }
            }
            if !ords.is_empty() {
                let avg = ords.iter().sum::<f64>() / ords.len() as f64;
                return Some((avg, 0.0));
            }
        }
    }
    // 座標射影: 路線ポリライン（ord 昇順ノード列）への最近点の
    // 補間 ord。端区間では直線延長で外挿する（終端隣接の半ICで
    // 接続先が終端の外側にある場合の符号を取るため）。
    // 射影guard（2026-12-27 戸田→福井北劣化の対処）: 射影先区間が
    // 1km未満（JCT構内・ランプ形状で路線方向を表さない。美女木JCT
    // →戸田区間は約0.16kmで西向き）または外挿 t が [-1, 2] の外
    // （誤差増幅。浦和南の射影は t=3.72 で都心方向と誤算された）
    // の区間は強い証拠に使わない。他区間で再射影し、それでも
    // 決まらなければ None（未確認に倒す）。
    let (lat, lon) = (xm.lat?, xm.lon?);
    let cand = store
        .statics
        .route_positions
        .get(&(route.to_string(), group.to_string()))?;
    if cand.len() < 2 {
        return None;
    }
    let kx = 111.32 * lat.to_radians().cos();
    let (px, py) = (lon * kx, lat * 110.57);
    let mut best: Option<(f64, f64)> = None;
    for w in cand.windows(2) {
        let (oa, la, loa) = w[0];
        let (ob, lb, lob) = w[1];
        if oa == ob {
            continue;
        }
        let (ax, ay) = (loa * kx, la * 110.57);
        let (bx, by) = (lob * kx, lb * 110.57);
        let (dx, dy) = (bx - ax, by - ay);
        let l2 = dx * dx + dy * dy;
        if l2 == 0.0 {
            continue;
        }
        // 射影guardはフラグ structural_guard で切れる（OFF時は
        // bad0fe7 以前の無条件射影に戻る）。
        if crate::flags::flags().structural_guard && l2.sqrt() < 1.0 {
            continue;
        }
        let t = ((px - ax) * dx + (py - ay) * dy) / l2;
        if crate::flags::flags().structural_guard && !(-1.0..=2.0).contains(&t) {
            continue;
        }
        let tc = t.clamp(0.0, 1.0);
        let d = ((px - (ax + tc * dx)).powi(2) + (py - (ay + tc * dy)).powi(2)).sqrt();
        let pos = oa + t * (ob - oa);
        if best.map(|(bd, _)| d < bd).unwrap_or(true) {
            best = Some((d, pos));
        }
    }
    best.map(|(d, pos)| (pos, d))
}

/// 最初/最後の hop に対する強い証拠の符号。射影距離が6kmを
/// 超える場合は符号を確定しない（遠方跳躍先の射影は路線の
/// 出口ジャンクションを表さない。サンプル実測で正当経路の
/// 誤判定は射影距離9km超に集中し、6km以内は逆乖離の検出に
/// 効いた）。
fn endpoint_strong_sign(
    store: &Store,
    graph: Option<&Graph>,
    endpoint: &str,
    neighbor: &str,
    entry: bool,
) -> Option<i64> {
    // 強い証拠は方向判定修正（4ae05b5）で導入。OFF時は使わない。
    if !crate::flags::flags().dir_verdict {
        return None;
    }
    let em = node_meta(store, endpoint)?;
    let eord = em.ord?;
    if em.route.is_empty() {
        return None;
    }
    let group = em.ord_group.as_deref().unwrap_or("");
    let (pos, proj_dist) = route_position(store, graph, neighbor, &em.route, group, endpoint)?;
    if proj_dist > 6.0 {
        return None;
    }
    let diff = if entry { pos - eord } else { eord - pos };
    if diff.abs() < 0.05 {
        return None;
    }
    Some(sign_i64(diff))
}

/// 禁止側ポータル跳躍の物理不可能判定（portal_violation_fix、測定用）。
///
/// 端点がハーフICで、経路の最初/最後の hop が別路線への跳躍
/// （kv ペア leg・ポータル双子）の場合、強い証拠は射影距離6km超や
/// 双子同座標で符号が決まらず Unknown になり、禁止側への直行表現
/// （御坊南→吹田JCT、富士吉田→中央道双子、代々木/幡ヶ谷→保土ヶ谷
/// バイパスのループ省略型）が採用されていた。
///
/// 判定は場当たり例外ではなく次の原則による:
/// 1. 跳躍先（双子の場合はその先のノード）の端点路線上の位置が
///    禁止側にある（射影距離の上限を外して符号だけ見る）。
/// 2. leg 距離表現が直行相当（ショートカット）である:
///    - 双子ポータル跳躍は距離0で、後続 leg は直行グラフ距離。
///    - kv ペアに当該車種の公表距離 d がある場合はループ込み
///      表現として残す（代々木 ordinary 51.4km）。
///    - 普通車 d があるのに当該車種 d が無く、leg 表現距離
///      （グラフ最短距離、無ければ座標推定 直線×1.3）が公表距離 d
///      以上ならループ込み表現として残す（小松川20.0≧18.4km型。
///      2026-12-29裁定で回帰確定11件）。表現距離が d 未満で、
///      座標推定に落ちる場合、またはグラフ最短距離が公表距離より
///      大きく短い場合はループ省略（37.1km型）。
///      閾値は割引なしの表現距離≧d と厳密に置く。kv d の列ずれ
///      （幡ヶ谷49.5kmは公式52.5kmより小さい／飯田橋75.9kmは公式
///      50.4kmより大きい）に対して、d が小さい側のずれでも
///      ショートカット表現（幡ヶ谷36.0km）は d 未満で落ち続け、
///      d が大きい側のずれでは残す条件が厳しくなるだけで
///      ショートカットを戻さない。是正確定88件は表現距離が
///      d より差2km超かつ9割未満であり、この条件では戻らない。
///    - 公表距離が全車種に無くペア料金だけがある場合は leg 距離が
///      グラフ最短距離で直行相当（御坊南型）。
///    - ペア自体が無い跳躍（みえ朝日型の合成境界）は落とさない。
fn portal_shortcut_violation(
    store: &Store,
    graph: Option<&Graph>,
    endpoint: &str,
    path: &[String],
    entry: bool,
    dir: f64,
    vc: Option<VehicleClass>,
) -> bool {
    if !crate::flags::flags().portal_violation_fix {
        return false;
    }
    let vc = match vc {
        Some(v) => v,
        None => return false,
    };
    if path.len() < 2 {
        return false;
    }
    let em = match node_meta(store, endpoint) {
        Some(m) => m,
        None => return false,
    };
    if em.access.as_deref() != Some("half") || em.route.is_empty() {
        return false;
    }
    let eord = match em.ord {
        Some(o) => o,
        None => return false,
    };
    let neighbor = if entry { &path[1] } else { &path[path.len() - 2] };
    if neighbor == endpoint {
        return false;
    }
    let nm = match node_meta(store, neighbor) {
        Some(m) => m,
        None => return false,
    };
    let group = em.ord_group.as_deref().unwrap_or("");
    if nm.route == em.route && nm.ord_group.as_deref().unwrap_or("") == group {
        return false;
    }
    // 双子ポータル（同座標・portal_adj）かどうか。
    let twin = store
        .statics
        .portal_adj
        .get(endpoint)
        .map(|peers| peers.iter().any(|p| p == neighbor))
        .unwrap_or(false)
        || match (em.lat, em.lon, nm.lat, nm.lon) {
            (Some(a), Some(b), Some(c), Some(d)) => {
                (a - c).abs() < 0.002 && (b - d).abs() < 0.002
            }
            _ => false,
        };
    let effective: &String = if twin && path.len() >= 3 {
        if entry { &path[2] } else { &path[path.len() - 3] }
    } else if twin {
        // 双子だけの step 経路では先が見えないため判定しない
        // （全体経路の判定で捕捉する）。
        return false;
    } else {
        neighbor
    };
    if effective == endpoint {
        return false;
    }
    let pos = match route_position(store, graph, effective, &em.route, group, endpoint) {
        Some((pos, _)) => pos,
        // 射影guard（区間1km未満・外挿t範囲外）で位置が決まらない
        // 遠方跳躍先は、guard無しの最近点射影で符号だけ取る
        // （御坊南→吹田JCTは全区間 t>2 で位置表・射影とも None）。
        None => match portal_projection_pos(store, effective, &em.route, group) {
            Some(pos) => pos,
            None => return false,
        },
    };
    let diff = if entry { pos - eord } else { eord - pos };
    if diff.abs() < 0.05 || sign_i64(diff) as f64 == dir {
        return false;
    }
    // ここから禁止側。距離表現が直行相当かを見る。
    if twin {
        return true;
    }
    let pair_vc = store
        .pairs
        .get(endpoint, neighbor, vc)
        .or_else(|| store.pairs.get(neighbor, endpoint, vc));
    if let Some(p) = pair_vc {
        if p.d.map(|d| d > 0.0).unwrap_or(false) {
            // 公表距離込み（ループ込み）表現は残す。
            return false;
        }
    }
    let ord_d = store
        .pairs
        .get(endpoint, neighbor, VehicleClass::Ordinary)
        .or_else(|| store.pairs.get(neighbor, endpoint, VehicleClass::Ordinary))
        .and_then(|p| p.d)
        .filter(|d| *d > 0.0);
    if let Some(d) = ord_d {
        // leg 表現距離は leg_dist_km と同じ決定（当該車種 d は無いので
        // グラフ最短距離、無ければ座標推定 直線×1.3）。
        // 表現距離が公表距離 d 以上ならループ込み表現として残す
        // （小松川→三郷JCT 推定20.0km≧公式18.4km、一之江20.4≧19.8、
        // 芝公園→三郷JCT 29.5≧22.0。回帰確定11件）。
        // 代々木→保土ヶ谷バイパスは公表51.4km（ループ込み）に対し
        // 推定37.1kmで d 未満のため、ループ省略型として落ちる。
        // 境界（子安15.5<17.1km、西神田23.8<24.3km）は d 未満なので
        // 従来どおり落ちる（未確定のまま、ここでは救済しない）。
        let gd = graph_dist_km(graph, endpoint, neighbor);
        let expr = if gd > 0.0 {
            gd
        } else {
            est_dist_km(store, endpoint, neighbor)
        };
        if expr >= d {
            return false;
        }
        return gd == 0.0 || (gd < d - 2.0 && gd < d * 0.9);
    }
    // 公表距離が全車種に無いペア料金 leg は距離がグラフ最短
    // （直行相当）。ペア自体が無い合成境界は落とさない。
    pair_vc
        .map(|p| p.n.is_some() || p.e.is_some())
        .unwrap_or(false)
}


/// guard無しの路線ポリライン最近点射影（補間ord）。遠方跳躍先の
/// 禁止側符号を取るためだけに使う。距離は返さない。
fn portal_projection_pos(
    store: &Store,
    x: &str,
    route: &str,
    group: &str,
) -> Option<f64> {
    let xm = node_meta(store, x)?;
    let (lat, lon) = (xm.lat?, xm.lon?);
    let cand = store
        .statics
        .route_positions
        .get(&(route.to_string(), group.to_string()))?;
    if cand.len() < 2 {
        return None;
    }
    let kx = 111.32 * lat.to_radians().cos();
    let (px, py) = (lon * kx, lat * 110.57);
    let mut best: Option<(f64, f64)> = None;
    for w in cand.windows(2) {
        let (oa, la, loa) = w[0];
        let (ob, lb, lob) = w[1];
        if oa == ob {
            continue;
        }
        let (ax, ay) = (loa * kx, la * 110.57);
        let (bx, by) = (lob * kx, lb * 110.57);
        let (dx, dy) = (bx - ax, by - ay);
        let l2 = dx * dx + dy * dy;
        if l2 == 0.0 {
            continue;
        }
        let t = ((px - ax) * dx + (py - ay) * dy) / l2;
        let tc = t.clamp(0.0, 1.0);
        let d = ((px - (ax + tc * dx)).powi(2) + (py - (ay + tc * dy)).powi(2)).sqrt();
        let pos = oa + t * (ob - oa);
        if best.map(|(bd, _)| d < bd).unwrap_or(true) {
            best = Some((d, pos));
        }
    }
    best.map(|(_, pos)| pos)
}


/// 終端ポータル跳躍の符号（terminal_portal_strict）。
/// 方向制限のある端点で最初/最後の hop がポータル双子または
/// 別路線への跳躍（グラフ辺で結ばれた同路線隣接でない）場合、
/// 跳躍先（双子ならその先）の端点路線上の射影位置から進行符号を
/// 返す。跳躍でなければ None、跳躍だが符号が決まらなければ
/// Some(None)。東京IC型（首都高3号 STN-032 から東京ICへ直接
/// 終端する物理不可能な跳躍）は射影が終端の外側に落ち符号が
/// 禁止側になる。
fn terminal_jump_sign(
    store: &Store,
    graph: Option<&Graph>,
    endpoint: &str,
    path: &[String],
    entry: bool,
) -> Option<Option<i64>> {
    if !crate::flags::flags().terminal_portal_strict || path.len() < 2 {
        return None;
    }
    let em = node_meta(store, endpoint)?;
    let eord = em.ord?;
    if em.route.is_empty() {
        return None;
    }
    let neighbor = if entry { &path[1] } else { &path[path.len() - 2] };
    if neighbor == endpoint {
        return None;
    }
    let nm = node_meta(store, neighbor)?;
    let group = em.ord_group.as_deref().unwrap_or("");
    let twin = store
        .statics
        .portal_adj
        .get(endpoint)
        .map(|peers| peers.iter().any(|p| p == neighbor))
        .unwrap_or(false);
    // 範囲限定（2026-12-31 実測）: 別路線への pair leg 跳躍一般に
    // 広げると正当候補を大量に落とした（全国eligible無回答化130件・
    // 標本6件・729型距離膨張）。終端ポータル跳躍＝路線終端
    // （ord最小/最大）の端点とポータル双子の間の hop に限る。
    if !twin {
        return None;
    }
    let _ = nm;
    let nodes = route_nodes(store, &em.route, group);
    let is_terminal = nodes
        .first()
        .map(|(_, o)| (o - eord).abs() < 0.05)
        .unwrap_or(false)
        || nodes
            .last()
            .map(|(_, o)| (o - eord).abs() < 0.05)
            .unwrap_or(false);
    if !is_terminal {
        return None;
    }
    let effective: &String = if twin && path.len() >= 3 {
        if entry { &path[2] } else { &path[path.len() - 3] }
    } else if twin {
        return Some(None);
    } else {
        neighbor
    };
    if effective == endpoint {
        return Some(None);
    }
    let pos = match route_position(store, graph, effective, &em.route, group, endpoint) {
        Some((pos, _)) => pos,
        None => match portal_projection_pos(store, effective, &em.route, group) {
            Some(pos) => pos,
            None => return Some(None),
        },
    };
    let diff = if entry { pos - eord } else { eord - pos };
    if diff.abs() < 0.05 {
        return Some(None);
    }
    Some(Some(sign_i64(diff)))
}

/// endpoint_portal_block: 旅程端点直後の hop 列がデータの
/// entry/exit_blocked_hops と前方一致するか。要素はノードID or
/// 路線ID。entry は path[1..]、exit は path[..len-1] の末尾列で見る。
fn endpoint_hops_blocked(
    store: &Store,
    endpoint: &str,
    path: &[String],
    entry: bool,
) -> bool {
    if !crate::flags::flags().endpoint_portal_block || path.len() < 2 {
        return false;
    }
    let em = match node_meta(store, endpoint) {
        Some(m) => m,
        None => return false,
    };
    let seqs = if entry { &em.entry_blocked_hops } else { &em.exit_blocked_hops };
    if seqs.is_empty() {
        return false;
    }
    // 経路が端点で始まる/終わる場合のみ（leg経路・step経路とも満たす）
    if entry && path.first().map(|s| s.as_str()) != Some(endpoint) {
        return false;
    }
    if !entry && path.last().map(|s| s.as_str()) != Some(endpoint) {
        return false;
    }
    let hop_match = |pat: &str, node: &str| -> bool {
        pat == node
            || node_meta(store, node).map(|m| m.route == pat).unwrap_or(false)
    };
    seqs.iter().any(|seq| {
        if seq.is_empty() || seq.len() > path.len() - 1 {
            return false;
        }
        if entry {
            seq.iter().enumerate().all(|(i, pat)| hop_match(pat, &path[1 + i]))
        } else {
            let start = path.len() - 1 - seq.len();
            seq.iter().enumerate().all(|(i, pat)| hop_match(pat, &path[start + i]))
        }
    })
}

fn entry_verdict(
    store: &Store,
    graph: Option<&Graph>,
    from_id: &str,
    path: &[String],
    peer: Option<&str>,
    vc: Option<VehicleClass>,
) -> DirVerdict {
    if endpoint_hops_blocked(store, from_id, path, true) {
        return DirVerdict::Violation;
    }
    let dir = match node_meta(store, from_id).and_then(|m| m.entry_dir) {
        Some(d) => d,
        None => return DirVerdict::Ok,
    };
    if !crate::flags::flags().dir_verdict {
        // 旧判定（4ae05b5 以前）: peer符号を最優先し、無ければ
        // 経路中の最初の同路線符号、どちらも無ければ無条件で可
        // （fallthrough）。
        if let Some(peer) = peer {
            if let Some(sign) = ord_sign_of(store, from_id, peer) {
                if sign != 0 {
                    return if sign as f64 == dir {
                        DirVerdict::Ok
                    } else {
                        DirVerdict::Violation
                    };
                }
            }
        }
        for id in path.iter().skip(1) {
            if let Some(sign) = ord_sign_of(store, from_id, id) {
                if sign != 0 {
                    return if sign as f64 == dir {
                        DirVerdict::Ok
                    } else {
                        DirVerdict::Violation
                    };
                }
            }
        }
        return DirVerdict::Ok;
    }
    if path.len() < 2 {
        return DirVerdict::Unknown;
    }
    if let Some(sign) = endpoint_strong_sign(store, graph, from_id, &path[1], true) {
        return if sign as f64 == dir {
            DirVerdict::Ok
        } else {
            DirVerdict::Violation
        };
    }
    // 禁止側ポータル跳躍は peer 符号より先に見る。遠方 peer の
    // 射影符号は偶然許可側に倒れることがあり（御坊南→福岡で
    // peer 射影が南端に落ち entry_dir と一致）、物理不可能な
    // 跳躍を Ok にしてしまうため。
    if portal_shortcut_violation(store, graph, from_id, path, true, dir, vc) {
        return DirVerdict::Violation;
    }
    if let Some(peer) = peer {
        if let Some(sign) = ord_sign_of(store, from_id, peer) {
            if sign != 0 {
                return if sign as f64 == dir {
                    DirVerdict::Ok
                } else {
                    DirVerdict::Violation
                };
            }
        }
    }
    if let Some(sign) = weak_sign(store, from_id, path, true) {
        return if sign as f64 == dir {
            DirVerdict::Ok
        } else {
            DirVerdict::Violation
        };
    }
    // terminal_portal_strict: 終端ポータル跳躍は確定OKでなければ
    // Unknown 素通りにしない。
    if let Some(jump_sign) = terminal_jump_sign(store, graph, from_id, path, true) {
        return match jump_sign {
            Some(sign) if sign as f64 == dir => DirVerdict::Ok,
            _ => DirVerdict::Violation,
        };
    }
    DirVerdict::Unknown
}

fn exit_verdict(
    store: &Store,
    graph: Option<&Graph>,
    to_id: &str,
    path: &[String],
    peer: Option<&str>,
    vc: Option<VehicleClass>,
) -> DirVerdict {
    if endpoint_hops_blocked(store, to_id, path, false) {
        return DirVerdict::Violation;
    }
    let dir = match node_meta(store, to_id).and_then(|m| m.exit_dir) {
        Some(d) => d,
        None => return DirVerdict::Ok,
    };
    if !crate::flags::flags().dir_verdict {
        // 旧判定（entry_verdict の旧判定と対）。
        if let Some(peer) = peer {
            if let Some(sign) = ord_sign_of(store, peer, to_id) {
                if sign != 0 {
                    return if sign as f64 == dir {
                        DirVerdict::Ok
                    } else {
                        DirVerdict::Violation
                    };
                }
            }
        }
        let upto = path.len().saturating_sub(1);
        for id in path[..upto].iter().rev() {
            if let Some(sign) = ord_sign_of(store, id, to_id) {
                if sign != 0 {
                    return if sign as f64 == dir {
                        DirVerdict::Ok
                    } else {
                        DirVerdict::Violation
                    };
                }
            }
        }
        return DirVerdict::Ok;
    }
    if path.len() < 2 {
        return DirVerdict::Unknown;
    }
    let neighbor = &path[path.len() - 2];
    if let Some(sign) = endpoint_strong_sign(store, graph, to_id, neighbor, false) {
        return if sign as f64 == dir {
            DirVerdict::Ok
        } else {
            DirVerdict::Violation
        };
    }
    if portal_shortcut_violation(store, graph, to_id, path, false, dir, vc) {
        return DirVerdict::Violation;
    }
    if let Some(peer) = peer {
        if let Some(sign) = ord_sign_of(store, peer, to_id) {
            if sign != 0 {
                return if sign as f64 == dir {
                    DirVerdict::Ok
                } else {
                    DirVerdict::Violation
                };
            }
        }
    }
    if let Some(sign) = weak_sign(store, to_id, path, false) {
        return if sign as f64 == dir {
            DirVerdict::Ok
        } else {
            DirVerdict::Violation
        };
    }
    if let Some(jump_sign) = terminal_jump_sign(store, graph, to_id, path, false) {
        return match jump_sign {
            Some(sign) if sign as f64 == dir => DirVerdict::Ok,
            _ => DirVerdict::Violation,
        };
    }
    DirVerdict::Unknown
}

fn entry_dir_ok(
    store: &Store,
    graph: Option<&Graph>,
    from_id: &str,
    path: &[String],
    peer: Option<&str>,
    vc: Option<VehicleClass>,
) -> bool {
    entry_verdict(store, graph, from_id, path, peer, vc) != DirVerdict::Violation
}

fn exit_dir_ok(
    store: &Store,
    graph: Option<&Graph>,
    to_id: &str,
    path: &[String],
    peer: Option<&str>,
    vc: Option<VehicleClass>,
) -> bool {
    exit_verdict(store, graph, to_id, path, peer, vc) != DirVerdict::Violation
}

fn endpoint_dir_ok(
    store: &Store,
    graph: Option<&Graph>,
    from_id: &str,
    to_id: &str,
    path: &[String],
    vc: Option<VehicleClass>,
) -> bool {
    entry_dir_ok(store, graph, from_id, path, Some(to_id), vc)
        && exit_dir_ok(store, graph, to_id, path, Some(from_id), vc)
}

/// leg の進入・退出符号（leg 始点路線・終点路線上の進行符号）。
/// 合成 leg の跳躍先/元位置から決める強い証拠を優先し、
/// 無ければ leg 経路中の同路線ノード符号を使う。
fn leg_entry_sign(
    store: &Store,
    graph: Option<&Graph>,
    from: &str,
    to: &str,
    path: &[String],
) -> Option<i64> {
    let neighbor = if path.len() >= 2 && path[0] == from {
        path[1].as_str()
    } else {
        to
    };
    if neighbor == from {
        return None;
    }
    if let Some(s) = endpoint_strong_sign(store, graph, from, neighbor, true) {
        return Some(s);
    }
    for id in path.iter().skip(1) {
        if let Some(sign) = ord_sign_of(store, from, id) {
            if sign != 0 {
                return Some(sign);
            }
        }
    }
    None
}

fn leg_exit_sign(
    store: &Store,
    graph: Option<&Graph>,
    from: &str,
    to: &str,
    path: &[String],
) -> Option<i64> {
    let neighbor = if path.len() >= 2 && path[path.len() - 1] == to {
        path[path.len() - 2].as_str()
    } else {
        from
    };
    if neighbor == to {
        return None;
    }
    if let Some(s) = endpoint_strong_sign(store, graph, to, neighbor, false) {
        return Some(s);
    }
    let upto = path.len().saturating_sub(1);
    for id in path[..upto].iter().rev() {
        if let Some(sign) = ord_sign_of(store, id, to) {
            if sign != 0 {
                return Some(sign);
            }
        }
    }
    None
}

fn fill_leg_signs(
    store: &Store,
    graph: Option<&Graph>,
    leg: &mut LegResult,
    from: &str,
    to: &str,
) {
    leg.entry_sign = leg_entry_sign(store, graph, from, to, &leg.path);
    leg.exit_sign = leg_exit_sign(store, graph, from, to, &leg.path);
}

/// 折り返し（同一路線で符号反転）がそのノードで可能か。
/// 退出は sign_in 方向の出口、再進入は sign_out 方向の入口が
/// 要る。JCT・接続ノードは一般出入が無くてもループランプで
/// 折り返せる場合があるため対象外（違反にしない）。
fn turnaround_feasible(store: &Store, node: &str, sign_in: i64, sign_out: i64) -> bool {
    let m = match node_meta(store, node) {
        Some(m) => m,
        None => return true,
    };
    if m.kind == "jct" || m.kind == "connection" {
        return true;
    }
    if m.exit.as_deref() == Some("no") || m.entry.as_deref() == Some("no") {
        return false;
    }
    if let Some(d) = m.exit_dir {
        if d != sign_in as f64 {
            return false;
        }
    }
    if let Some(d) = m.entry_dir {
        if d != sign_out as f64 {
            return false;
        }
    }
    true
}

/// leg 連結部での折り返し不可判定。前 leg の退出符号と次 leg の
/// 進入符号が同一ジャンクションで反転し、そのノードで退出・
/// 再進入ができない場合は違反（城南宮北型: 鴨川東で北行到着
/// から南行出発は出口・入口とも方向が合わない）。
fn leg_reversal_infeasible(store: &Store, prev: &CompLeg, leg: &CompLeg) -> bool {
    // leg符号保持＋折り返し不可判定は方向判定修正（4ae05b5）の一部。
    if !crate::flags::flags().dir_verdict {
        return false;
    }
    if prev.to != leg.from {
        return false;
    }
    match (prev.exit_sign, leg.entry_sign) {
        (Some(s1), Some(s2)) if s1 != 0 && s2 != 0 && s1 != s2 => {
            // 符号が同一路線上のものか確認する（ジャンクション
            // ノードの路線で両符号が定義されている場合のみ）
            !turnaround_feasible(store, &leg.from, s1, s2)
        }
        _ => false,
    }
}

/// 経路全体の方向違反検査。戻り値は (経路内位置, 種別)。
/// - 端点判定（entry/exit_verdict）
/// - 同一路線の連続3ノードでの符号反転（折り返し不可ノード）
/// - 跳躍 leg のグラフ最短路展開が旅程端点を内部に含む場合
///   （目的地を過ぎて戻る/出発地へ戻る合成。折り返し先が
///   フルICまたは方向適合の半ICなら正当な折り返しとして許す。
///   ETC専用ICでの折り返しは公式経路に現れないため許さない:
///   福島→巨椋の宇治西、御坊→中国池田の宝塚が該当）
fn path_direction_violation(
    store: &Store,
    graph: Option<&Graph>,
    from_id: &str,
    to_id: &str,
    path: &[String],
    // 構造規則A（展開再訪）を適用するか。fallback/再試行候補のみ
    // true（通常段の既存回答経路を落とさないため。吉岡温泉→三瀬は
    // 通常段 base 候補がAで落ちると国道7号合成の採用条件も崩れて
    // 正当回答が無回答化した）。規則Bは常時適用する。
    apply_revisit_rule: bool,
    vc: Option<VehicleClass>,
) -> Option<(usize, &'static str)> {
    if path.len() < 2 {
        return None;
    }
    if entry_verdict(store, graph, from_id, path, Some(to_id), vc) == DirVerdict::Violation {
        return Some((0, "entry"));
    }
    if exit_verdict(store, graph, to_id, path, Some(from_id), vc) == DirVerdict::Violation {
        return Some((path.len() - 1, "exit"));
    }
    if !crate::flags::flags().dir_verdict {
        // 旧判定では端点判定のみ（折り返し・跳躍展開検査は
        // 4ae05b5 で導入）。構造規則は別フラグで判定する。
        return structural_violation(store, graph, from_id, to_id, path, apply_revisit_rule);
    }
    // 同一路線連続3ノードの折り返し
    for i in 1..path.len() - 1 {
        let (a, b, c) = (&path[i - 1], &path[i], &path[i + 1]);
        if let (Some(s1), Some(s2)) = (ord_sign_of(store, a, b), ord_sign_of(store, b, c)) {
            if s1 != 0 && s2 != 0 && s1 != s2 {
                // a,b,c が同一路線であることは ord_sign_of が保証する
                // （b の路線が a とも c とも一致する場合のみ両方 Some）
                if !turnaround_feasible(store, b, s1, s2) {
                    return Some((i, "reversal"));
                }
            }
        }
    }
    // 跳躍 leg の展開が端点を含む場合
    let g = graph?;
    for i in 0..path.len() - 1 {
        let (u, v) = (&path[i], &path[i + 1]);
        if u == v {
            continue;
        }
        let direct = g
            .adj
            .get(u)
            .map(|es| es.iter().any(|e| &e.to == v))
            .unwrap_or(false);
        if direct {
            continue;
        }
        if store
            .statics
            .portal_adj
            .get(u)
            .map(|peers| peers.iter().any(|p| p == v))
            .unwrap_or(false)
        {
            continue;
        }
        if !g.adj.contains_key(u) || !g.adj.contains_key(v) {
            continue;
        }
        let sp = match expansion_shortest_path(g, u, v) {
            Some(p) => p,
            None => continue,
        };
        if sp.len() < 3 {
            continue;
        }
        let interior = &sp[1..sp.len() - 1];
        let hits_from = interior.iter().any(|n| n == from_id);
        let hits_to = interior.iter().any(|n| n == to_id);
        if !hits_from && !hits_to {
            continue;
        }
        // 折り返し先と符号を決める
        let (turn_node, endpoint, contains_to) = if hits_to {
            (v.as_str(), to_id, true)
        } else {
            (u.as_str(), from_id, false)
        };
        let k = sp.iter().position(|n| n == endpoint).unwrap();
        let em = node_meta(store, endpoint);
        let (route, group) = match em {
            Some(m) => (m.route.clone(), m.ord_group.clone().unwrap_or_default()),
            None => continue,
        };
        let pos_of = |id: &str| -> Option<f64> {
            route_position(store, graph, id, &route, &group, endpoint).map(|(p, _)| p)
        };
        let (prev_pos, next_pos) = (pos_of(&sp[k - 1]), pos_of(&sp[k + 1]));
        let exp_sign = match (prev_pos, next_pos) {
            (Some(a), Some(b)) if (b - a).abs() >= 0.05 => sign_i64(b - a),
            _ => continue,
        };
        let (sign_in, sign_out) = if contains_to {
            (exp_sign, -exp_sign)
        } else {
            (-exp_sign, exp_sign)
        };
        let tm = node_meta(store, turn_node);
        let access = tm.and_then(|m| m.access.as_deref()).unwrap_or("");
        let feasible = access == "full"
            || (tm.map(|m| m.entry.as_deref() == Some("ok") && m.exit.as_deref() == Some("ok"))
                .unwrap_or(false)
                && turnaround_feasible(store, turn_node, sign_in, sign_out));
        if !feasible {
            return Some((i, "expansion"));
        }
    }
    // 構造規則A/B（2026-12-27 新規大回り「公式無回答・置換型」対処）。
    // 候補段階で除外して次善探索へ回す（最終回答を無回答に固定
    // しない）。規則Bは常時適用（調査実測で旧回答202件・正当16・
    // 旧クリーン27への掛かりは0）。規則Aは fallback/再試行/救済
    // 候補に絞る（apply_revisit_rule。旧回答202件中16件が近似展開
    // で掛かり、通常段に適用すると吉岡温泉→三瀬の正当回答が
    // 無回答化したため）。
    structural_violation(store, graph, from_id, to_id, path, apply_revisit_rule)
}

/// 構造規則A（展開経路の再訪）＋B（置換型）。戻り値は
/// (経路内位置, 種別)。位置は kv 圧縮段の遷移 ban 用に、
/// 違反が現れる hop の終点 index を返す。
fn structural_violation(
    store: &Store,
    graph: Option<&Graph>,
    from_id: &str,
    to_id: &str,
    path: &[String],
    apply_revisit_rule: bool,
) -> Option<(usize, &'static str)> {
    // 構造規則A/Bはフラグ structural_guard（bad0fe7）で切れる。
    if !crate::flags::flags().structural_guard {
        return None;
    }
    if path.len() < 2 {
        return None;
    }
    // 規則B（置換型）を先に見る（位置が端点で ban 単位が明確）。
    if let Some(v) = substitution_violation(store, graph, from_id, to_id, path) {
        return Some(v);
    }
    if !apply_revisit_rule {
        return None;
    }
    // 規則A: leg 内部まで展開した経路で端点以外のノード再訪。
    // 跳躍 hop はグラフ最短路で展開する（エンジン内部の leg 経路
    // そのものではない近似だが、跳躍 leg の実経路は保持されて
    // いないため。ord 区間展開は地理順でない路線で見かけの再訪を
    // 出すため使わない）。端点ノードだけの再訪（隣接IC折り返しの
    // オーバーシュート、東大阪南⇔八尾型）は免除する。
    let g = graph?;
    let mut expanded: Vec<(String, usize)> = vec![(path[0].clone(), 0)];
    for i in 0..path.len() - 1 {
        let (u, v) = (&path[i], &path[i + 1]);
        if u == v {
            continue;
        }
        let direct = g
            .adj
            .get(u)
            .map(|es| es.iter().any(|e| &e.to == v))
            .unwrap_or(false);
        let portal = store
            .statics
            .portal_adj
            .get(u)
            .map(|peers| peers.iter().any(|p| p == v))
            .unwrap_or(false);
        if direct || portal || !g.adj.contains_key(u) || !g.adj.contains_key(v) {
            expanded.push((v.clone(), i + 1));
            continue;
        }
        match expansion_shortest_path(g, u, v) {
            Some(sp) if sp.len() >= 2 => {
                for n in &sp[1..] {
                    expanded.push((n.clone(), i + 1));
                }
            }
            _ => expanded.push((v.clone(), i + 1)),
        }
    }
    if crate::flags::flags().rule_a_twin {
        // 代替案1: 双子群を同一視し、連続する同一視ノードを畳む。
        // 跳躍hop展開が双子ノード（同一地点の別表記）への
        // ping-pong を見かけの再訪として検出するのを防ぐ。
        // 規則A本来の対象（kv leg内部で実際にICへ戻る折り返し）は
        // 同一視後も再訪として残る。
        let canon = twin_cluster_canonical(g);
        let canon_of = |n: &str| canon.get(n).cloned().unwrap_or_else(|| n.to_string());
        let mut collapsed: Vec<(String, usize)> = Vec::new();
        for (node, pos) in &expanded {
            let c = canon_of(node);
            if collapsed.last().map(|(n, _)| n.as_str()) == Some(c.as_str()) {
                continue;
            }
            collapsed.push((c, *pos));
        }
        let endpoints = (canon_of(from_id), canon_of(to_id));
        return revisit_check(store, g, from_id, to_id, path, &collapsed, Some(&endpoints));
    }
    revisit_check(store, g, from_id, to_id, path, &expanded, None)
}

/// 規則Aの再訪判定本体。expanded は (ノード, 経路内位置) 列。
/// endpoints は同一視後の端点（rule_a_twin のみ。Noneなら from/to そのもの）。
fn revisit_check(
    store: &Store,
    g: &Graph,
    from_id: &str,
    to_id: &str,
    path: &[String],
    expanded: &[(String, usize)],
    endpoints: Option<&(String, String)>,
) -> Option<(usize, &'static str)> {
    let _ = path;
    let (ep_from, ep_to) = match endpoints {
        Some((a, b)) => (a.as_str(), b.as_str()),
        None => (from_id, to_id),
    };
    let mut seen: HashSet<&str> = HashSet::new();
    for (idx, (node, pos)) in expanded.iter().enumerate() {
        if idx > 0 && expanded[idx - 1].0 == *node {
            continue;
        }
        if !seen.insert(node.as_str()) {
            if node == ep_from || node == ep_to {
                continue;
            }
            // JCT・接続ノードだけの再訪は免除する。一般出入が無く
            // 連続走行のまま2回通ることは物理的に可能で、料金も
            // 連続走行として正しい（吉岡温泉→三瀬の base 候補は
            // 鶴岡JCT再訪のみで、これを落とすと国道7号合成の採用
            // 条件も崩れて正当回答が無回答化した）。除外するのは
            // ICでの折り返し（退出・再進入を連続走行料金で価格付け
            // する足寄→白糠・戸田→戸田西型）を含む再訪。
            let kind = node_meta(store, node)
                .map(|m| m.kind.as_str())
                .or_else(|| g.node_meta.get(node).map(|m| m.kind.as_str()));
            if kind == Some("jct") || kind == Some("connection") {
                continue;
            }
            return Some((*pos, "expanded_revisit"));
        }
    }
    None
}

/// 双子群（0km・route空の辺で結ばれたノード群）の代表元表。
/// 代表元は辞書順最小で決定的。相模湖東チェーンの0.0km辺は
/// route付きなので同一視しない（flip_trace 実測: 178群・371ノード）。
fn twin_cluster_canonical(
    graph: &Graph,
) -> std::rc::Rc<HashMap<String, String, FxBuildHasher>> {
    use std::cell::RefCell;
    thread_local! {
        static TWIN_CACHE: RefCell<HashMap<u64, std::rc::Rc<HashMap<String, String, FxBuildHasher>>, FxBuildHasher>> =
            RefCell::new(HashMap::default());
    }
    let gid = graph.graph_id();
    if let Some(hit) = TWIN_CACHE.with(|c| c.borrow().get(&gid).cloned()) {
        return hit;
    }
    let mut parent: HashMap<String, String, FxBuildHasher> = HashMap::default();
    fn find(parent: &mut HashMap<String, String, FxBuildHasher>, x: &str) -> String {
        let p = parent.get(x).cloned().unwrap_or_else(|| x.to_string());
        if p == x {
            return p;
        }
        let r = find(parent, &p);
        parent.insert(x.to_string(), r.clone());
        r
    }
    for (u, entries) in &graph.adj {
        for e in entries {
            if e.km == 0.0 && e.route.is_empty() {
                let (ru, rv) = (find(&mut parent, u), find(&mut parent, &e.to));
                if ru != rv {
                    let (keep, drop) = if ru < rv { (ru, rv) } else { (rv, ru) };
                    parent.insert(drop, keep);
                }
            }
        }
    }
    let mut map: HashMap<String, String, FxBuildHasher> = HashMap::default();
    let keys: Vec<String> = parent.keys().cloned().collect();
    for k in keys {
        let r = find(&mut parent, &k);
        if r != k {
            map.insert(k, r);
        }
    }
    let rc = std::rc::Rc::new(map);
    TWIN_CACHE.with(|c| {
        c.borrow_mut().insert(gid, rc.clone());
    });
    rc
}

/// 同一路線（route, ord_group）のノード列（ord 昇順、メモ化）。
fn route_nodes(
    store: &Store,
    route: &str,
    group: &str,
) -> std::rc::Rc<Vec<(String, f64)>> {
    use std::cell::RefCell;
    thread_local! {
        static ROUTE_NODES_CACHE: RefCell<HashMap<(String, String, String), std::rc::Rc<Vec<(String, f64)>>, FxBuildHasher>> =
            RefCell::new(HashMap::default());
    }
    let key = (
        store.meta.data_version.clone(),
        route.to_string(),
        group.to_string(),
    );
    if let Some(hit) = ROUTE_NODES_CACHE.with(|c| c.borrow().get(&key).cloned()) {
        return hit;
    }
    let mut nodes: Vec<(String, f64)> = store
        .meta
        .nodes
        .iter()
        .filter(|n| {
            n.route == route
                && n.ord_group.as_deref().unwrap_or("") == group
                && n.ord.is_some()
        })
        .map(|n| (n.id.clone(), n.ord.unwrap()))
        .collect();
    nodes.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    let rc = std::rc::Rc::new(nodes);
    ROUTE_NODES_CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        if cache.len() >= 1024 {
            cache.clear();
        }
        cache.insert(key, rc.clone());
    });
    rc
}

/// 方向を無視した最短路（グラフ辺＋同路線隣接＋ポータル）で
/// other から endpoint へ接近する際の、endpoint 直前のノード。
/// endpoint の隣接ノードを源とする多源 Dijkstra で「どの隣接
/// ノード経由で到達するか」を全ノード分ラベル付けし、endpoint
/// ごとにメモ化する（OD ごとに Dijkstra を回さないため）。
fn approach_predecessor(
    store: &Store,
    graph: Option<&Graph>,
    endpoint: &str,
    other: &str,
) -> Option<String> {
    use std::cell::RefCell;
    // 拡張グラフ（ノード index 化した隣接表）。データ版＋graph_id
    // が変わったら作り直す。
    struct ApproachGraph {
        key: (String, Option<u64>, u64),
        ids: Vec<String>,
        idx: HashMap<String, usize, FxBuildHasher>,
        adj: Vec<Vec<(usize, f64)>>,
    }
    thread_local! {
        static APPROACH_GRAPH: RefCell<Option<std::rc::Rc<ApproachGraph>>> =
            const { RefCell::new(None) };
        static APPROACH_LABELS: RefCell<HashMap<(String, Option<u64>, u64, String), std::rc::Rc<Vec<i32>>, FxBuildHasher>> =
            RefCell::new(HashMap::default());
    }
    let key = (
        store.meta.data_version.clone(),
        graph.map(|g| g.graph_id()),
        store.statics.id,
    );
    let ag = APPROACH_GRAPH.with(|cell| {
        let mut cell = cell.borrow_mut();
        if let Some(existing) = cell.as_ref() {
            if existing.key == key {
                return existing.clone();
            }
        }
        let mut ids: Vec<String> = Vec::new();
        let mut idx: HashMap<String, usize, FxBuildHasher> = HashMap::default();
        let intern = |ids: &mut Vec<String>,
                          idx: &mut HashMap<String, usize, FxBuildHasher>,
                          id: &str|
         -> usize {
            if let Some(&i) = idx.get(id) {
                return i;
            }
            let i = ids.len();
            ids.push(id.to_string());
            idx.insert(id.to_string(), i);
            i
        };
        for n in &store.meta.nodes {
            intern(&mut ids, &mut idx, &n.id);
        }
        if let Some(g) = graph {
            for (u, entries) in &g.adj {
                intern(&mut ids, &mut idx, u);
                for e in entries {
                    intern(&mut ids, &mut idx, &e.to);
                }
            }
        }
        for (u, peers) in &store.statics.portal_adj {
            intern(&mut ids, &mut idx, u);
            for p in peers {
                intern(&mut ids, &mut idx, p);
            }
        }
        let mut adj: Vec<Vec<(usize, f64)>> = vec![Vec::new(); ids.len()];
        let add_edge = |adj: &mut Vec<Vec<(usize, f64)>>, a: usize, b: usize, w: f64| {
            if a != b {
                adj[a].push((b, w));
                adj[b].push((a, w));
            }
        };
        if let Some(g) = graph {
            for (u, entries) in &g.adj {
                let ui = idx[u.as_str()];
                for e in entries {
                    let vi = idx[e.to.as_str()];
                    // adj は両方向に入っているため片方向だけ足す
                    if ui < vi {
                        add_edge(&mut adj, ui, vi, e.km.max(0.0));
                    }
                }
            }
        }
        for (u, peers) in &store.statics.portal_adj {
            let ui = idx[u.as_str()];
            for p in peers {
                let vi = idx[p.as_str()];
                if ui < vi {
                    add_edge(&mut adj, ui, vi, 0.0);
                }
            }
        }
        // 同路線隣接（ord 連続ノード）。都市高速などグラフ辺を持た
        // ない路線の接続を表す。重みは座標距離。
        let mut by_route: HashMap<(String, String), Vec<(f64, usize, f64, f64)>> =
            HashMap::new();
        for n in &store.meta.nodes {
            if n.route.is_empty() {
                continue;
            }
            if let (Some(ord), Some(lat), Some(lon)) = (n.ord, n.lat, n.lon) {
                by_route
                    .entry((n.route.clone(), n.ord_group.clone().unwrap_or_default()))
                    .or_default()
                    .push((ord, idx[n.id.as_str()], lat, lon));
            }
        }
        for nodes in by_route.values_mut() {
            nodes.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            for w in nodes.windows(2) {
                let (_, ai, la, loa) = w[0];
                let (_, bi, lb, lob) = w[1];
                let kx = 111.32 * ((la + lb) / 2.0).to_radians().cos();
                let d = ((loa - lob) * kx).powi(2) + ((la - lb) * 110.57).powi(2);
                add_edge(&mut adj, ai, bi, d.sqrt());
            }
        }
        let built = std::rc::Rc::new(ApproachGraph {
            key: key.clone(),
            ids,
            idx,
            adj,
        });
        *cell = Some(built.clone());
        built
    });
    let endpoint_idx = *ag.idx.get(endpoint)?;
    let other_idx = *ag.idx.get(other)?;
    let label_key = (key.0.clone(), key.1, key.2, endpoint.to_string());
    let labels = APPROACH_LABELS.with(|cell| {
        let mut cell = cell.borrow_mut();
        if let Some(hit) = cell.get(&label_key).cloned() {
            return hit;
        }
        // 多源 Dijkstra: 源は endpoint の隣接ノード（ラベル=自身、
        // 初期距離=辺重み）。endpoint 自身は通行不可（最短路が
        // endpoint を通り過ぎて戻る形を防ぐ）。
        let n = ag.ids.len();
        let mut dist = vec![f64::INFINITY; n];
        let mut label = vec![-1i32; n];
        let mut heap: std::collections::BinaryHeap<(std::cmp::Reverse<u64>, usize)> =
            std::collections::BinaryHeap::new();
        for &(nb, w) in &ag.adj[endpoint_idx] {
            if w < dist[nb] {
                dist[nb] = w;
                label[nb] = nb as i32;
                heap.push((std::cmp::Reverse(w.to_bits()), nb));
            }
        }
        while let Some((std::cmp::Reverse(bits), u)) = heap.pop() {
            let d = f64::from_bits(bits);
            if d > dist[u] {
                continue;
            }
            for &(v, w) in &ag.adj[u] {
                if v == endpoint_idx {
                    continue;
                }
                let nd = d + w;
                if nd < dist[v] - 1e-9 {
                    dist[v] = nd;
                    label[v] = label[u];
                    heap.push((std::cmp::Reverse(nd.to_bits()), v));
                }
            }
        }
        let rc = std::rc::Rc::new(label);
        if cell.len() >= 2048 {
            cell.clear();
        }
        cell.insert(label_key, rc.clone());
        rc
    });
    let pred = labels[other_idx];
    if pred < 0 {
        None
    } else {
        Some(ag.ids[pred as usize].clone())
    }
}

/// 構造規則Bの条件3（代替IC）+条件4（交差/相手位置）は経路に
/// 依存しないため (endpoint, other, entry) でメモ化する。
/// 戻り値は条件を満たす場合の代替IC id。
#[allow(clippy::too_many_arguments)]
fn substitution_alt_cond4(
    store: &Store,
    graph: Option<&Graph>,
    endpoint: &str,
    other: &str,
    entry: bool,
    em: &NodeMeta,
    eord: f64,
    forbidden_side: i64,
    group: &str,
) -> Option<String> {
    use std::cell::RefCell;
    thread_local! {
        static SUBST_CACHE: RefCell<HashMap<u64, (String, Option<u64>, String, String, bool, Option<String>), FxBuildHasher>> =
            RefCell::new(HashMap::default());
    }
    let gid = graph.map(|g| g.graph_id());
    let h = hash_str_parts(
        &[&store.meta.data_version, endpoint, other],
        gid.unwrap_or(u64::MAX) ^ (entry as u64),
    );
    if let Some(hit) = SUBST_CACHE.with(|c| {
        c.borrow().get(&h).and_then(|e| {
            if e.0 == store.meta.data_version
                && e.1 == gid
                && e.2 == endpoint
                && e.3 == other
                && e.4 == entry
            {
                Some(e.5.clone())
            } else {
                None
            }
        })
    }) {
        return hit;
    }
    let result = (|| -> Option<String> {
        let nodes = route_nodes(store, &em.route, group);
        let mut alt: Option<&(String, f64)> = None;
        for cand in nodes.iter() {
            let offset = cand.1 - eord;
            if sign_i64(offset) != forbidden_side || cand.0 == endpoint {
                continue;
            }
            let cm = match node_meta(store, &cand.0) {
                Some(m) => m,
                None => continue,
            };
            if cm.kind != "ic" && cm.kind != "smart_ic" {
                continue;
            }
            let accessible = matches!(cm.access.as_deref(), Some("full") | Some("etc_only"))
                && if entry {
                    cm.entry.as_deref() != Some("no")
                } else {
                    cm.exit.as_deref() != Some("no")
                };
            if !accessible {
                continue;
            }
            if alt
                .map(|a| offset.abs() < (a.1 - eord).abs())
                .unwrap_or(true)
            {
                alt = Some(cand);
            }
        }
        let alt = alt?;
        let mut other_routes: Vec<String> = Vec::new();
        if let Some(om) = node_meta(store, other) {
            if !om.route.is_empty() {
                other_routes.push(om.route.clone());
            }
        }
        if let Some(peers) = store.statics.portal_adj.get(other) {
            for p in peers {
                if let Some(pm) = node_meta(store, p) {
                    if !pm.route.is_empty() && !other_routes.contains(&pm.route) {
                        other_routes.push(pm.route.clone());
                    }
                }
            }
        }
        let other_on_forbidden_side =
            route_position(store, graph, other, &em.route, group, endpoint)
                .map(|(p, proj_dist)| {
                    proj_dist <= 6.0 && sign_i64(p - eord) == forbidden_side
                })
                .unwrap_or(false);
        let crosses = match graph {
            Some(g) => nodes.iter().any(|(id, ord)| {
                sign_i64(ord - eord) == forbidden_side
                    && other_routes
                        .iter()
                        .any(|r| g.transition_routes_cross(id, &em.route, r))
            }),
            None => false,
        };
        if !other_on_forbidden_side && !crosses {
            return None;
        }
        Some(alt.0.clone())
    })();
    SUBST_CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        if cache.len() >= 300_000 {
            let mut n = 0usize;
            cache.retain(|_, _| {
                n += 1;
                n % 2 == 0
            });
        }
        cache.insert(
            h,
            (
                store.meta.data_version.clone(),
                gid,
                endpoint.to_string(),
                other.to_string(),
                entry,
                result.clone(),
            ),
        );
    });
    result
}

thread_local! {
    /// no_answer_rescue 中だけ構造規則B（置換型）を迂回する。
    /// 山田IC型: 本線辺追加で西側正当経路が候補化したが、規則B
    /// 条件2（方向無視最短接近が禁止側=東金経由）が全候補を
    /// 落とし無回答化した。救済は無回答時のみで、方向・物理・
    /// restricted pair 検査は迂回しない。
    static SUBST_BYPASS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn subst_bypass() -> bool {
    SUBST_BYPASS.with(|c| c.get())
}

fn set_subst_bypass(v: bool) {
    SUBST_BYPASS.with(|c| c.set(v));
}

/// 構造規則B（置換型）: 半IC端点について次の全てが揃う候補を
/// 除外する（小牧→尾西型。公式は一宮西へ置換し尾西では答えない）。
/// 1. 新経路の接近（entry）／退出（exit）符号は許可方向に合う。
/// 2. 方向無視最短路ではその端点へ禁止方向から接近／退出する
///    （相手は禁止側にいる）。
/// 3. 禁止側に退出可能（entry側は進入可能）な最寄り代替ICがあり、
///    新経路はそれを通らない。
/// 4. 相手側の路線（ポータル双子路線含む）が端点路線と禁止側の
///    JCTで直接交差する（transitions表）、または相手自体が端点
///    路線の禁止側にいる。
/// 条件4が無いと遠方ODで半ICへ回り込む正当経路（園原・三瀬・
/// 柏原等）を大量に落とす（調査実測: 条件4なしでは正当16中7件・
/// 旧クリーン27中9件が掛かる）。
fn substitution_violation(
    store: &Store,
    graph: Option<&Graph>,
    from_id: &str,
    to_id: &str,
    path: &[String],
) -> Option<(usize, &'static str)> {
    if subst_bypass() {
        return None;
    }
    // (endpoint, other, entry側か, 経路位置)
    let sides = [
        (from_id, to_id, true, 0usize),
        (to_id, from_id, false, path.len() - 1),
    ];
    for (endpoint, other, entry, pos) in sides {
        let em = match node_meta(store, endpoint) {
            Some(m) => m,
            None => continue,
        };
        let dir = match if entry { em.entry_dir } else { em.exit_dir } {
            Some(d) if d != 0.0 => d,
            _ => continue,
        };
        let eord = match em.ord {
            Some(o) => o,
            None => continue,
        };
        if em.route.is_empty() {
            continue;
        }
        let group = em.ord_group.as_deref().unwrap_or("");
        // 条件1: 新経路の符号が許可方向に合う（強い証拠で確定する
        // 場合のみ。未確認では除外しない）。
        let neighbor = if entry { &path[1] } else { &path[path.len() - 2] };
        if endpoint_strong_sign(store, graph, endpoint, neighbor, entry)
            != Some(sign_i64(dir))
        {
            continue;
        }
        // 禁止側の ord 符号（端点から見た代替IC・交差JCTの側）。
        // exit: 許可接近は -dir 側から、禁止側は +dir 側。
        // entry: 許可退出は +dir 側へ、禁止側は -dir 側。
        let forbidden_side = if entry { -sign_i64(dir) } else { sign_i64(dir) };
        // 条件3+4（経路非依存部はメモ化）
        let alt = match substitution_alt_cond4(
            store,
            graph,
            endpoint,
            other,
            entry,
            em,
            eord,
            forbidden_side,
            group,
        ) {
            Some(a) => a,
            None => continue,
        };
        if path.iter().any(|n| n == &alt) {
            continue;
        }
        // 条件2: 方向無視最短路の接近／退出が禁止方向。
        let pred = match approach_predecessor(store, graph, endpoint, other) {
            Some(p) => p,
            None => continue,
        };
        let pred_pos = match route_position(store, graph, &pred, &em.route, group, endpoint) {
            Some((p, _)) => p,
            None => continue,
        };
        let approach_sign = if entry {
            sign_i64(pred_pos - eord)
        } else {
            sign_i64(eord - pred_pos)
        };
        if approach_sign == -sign_i64(dir) {
            return Some((pos, "substitution"));
        }
    }
    None
}

/// 跳躍展開検査用のグラフ最短路（メモ化）。候補探索の中で
/// 同じ跳躍が繰り返し検査されるため。
fn expansion_shortest_path(
    graph: &Graph,
    u: &str,
    v: &str,
) -> Option<std::rc::Rc<Vec<String>>> {
    use std::cell::RefCell;
    thread_local! {
        static EXP_CACHE: RefCell<HashMap<(u64, String, String), Option<std::rc::Rc<Vec<String>>>, FxBuildHasher>> =
            RefCell::new(HashMap::default());
    }
    let key = (graph.graph_id(), u.to_string(), v.to_string());
    if let Some(hit) = EXP_CACHE.with(|c| c.borrow().get(&key).cloned()) {
        return hit;
    }
    let result = graph
        .shortest_path(u, v)
        .map(|(_, p)| std::rc::Rc::new(p));
    EXP_CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        if cache.len() >= 200_000 {
            cache.clear();
        }
        cache.insert(key, result.clone());
    });
    result
}

/// 物理検査: 組み立て経路が再訪・即時Uターン・ns区間を含まないか。
/// 全段の候補にかけ、違反候補は採用しない（2026-12-27 方針。
/// 72e で banned 再試行候補が物理違反3,169件を量産した是正）。
/// graph が無い場合は ns 判定ができないため再訪/Uターンのみ見る。
fn physical_ok(graph: Option<&Graph>, path: &[String]) -> bool {
    // 全段物理検査はフラグ physical_check（f0f863b/86fd497）で切れる。
    if !crate::flags::flags().physical_check {
        return true;
    }
    match graph {
        Some(g) => g.physical_violation(path).is_none(),
        None => {
            let mut seen: HashSet<&str> = HashSet::new();
            for (i, n) in path.iter().enumerate() {
                if i >= 2 && path[i] == path[i - 2] {
                    return false;
                }
                if !seen.insert(n.as_str()) {
                    return false;
                }
            }
            true
        }
    }
}

fn body_physical_ok(graph: Option<&Graph>, body: &FareBody) -> bool {
    let ids: Vec<String> = body.passed.iter().map(|(id, _)| id.clone()).collect();
    physical_ok(graph, &ids)
}

/// leg の端点方向判定指定。entry_peer が Some(peer) のとき leg
/// 始点 a は旅程の出発端点で、peer は本来の OD 相手（ultimate
/// destination）。exit_peer が Some(peer) のとき leg 終点 b は
/// 旅程の到着端点で、peer は本来の OD 相手（ultimate origin）。
/// None の端点は方向判定しない（合成の中間 leg）。
#[derive(Clone, Copy)]
struct EndpointDir<'a> {
    entry_peer: Option<&'a str>,
    exit_peer: Option<&'a str>,
    // ETC16: 通常料金抑制が計算前に確定する ETC専用端点ODか
    // （TS EndpointDir.etcOnly 同一意味論）。
    etc_only: bool,
}

/// leg が旅程そのもの（a=出発端点・b=到着端点で peer が互いを
/// 指す直接 OD leg）か。構造規則A/Bは旅程端点に対して定義される
/// ため、leg 候補段階では直接 OD leg にだけ適用する（合成の
/// 中間 leg は最終経路全体の検査で見る）。
fn is_direct_od_leg(endpoint_dir: EndpointDir, a: &str, b: &str) -> bool {
    endpoint_dir.entry_peer == Some(b) && endpoint_dir.exit_peer == Some(a)
}

/// 国道7号辺を禁止した制限準拠最短路（方向ゲートの代替路用、TS同一）。
fn route7_banned_shortest(graph: &Graph, a: &str, b: &str) -> Option<(f64, Vec<String>)> {
    let (x, y) = ROUTE7_SPLIT_NODES;
    let banned: std::collections::HashSet<String> =
        [format!("{x}\0{y}"), format!("{y}\0{x}")].into_iter().collect();
    graph.shortest_path_banned_edges_compliant(a, b, &banned)
}

fn compliant_shortest_leg(
    store: &Store,
    graph: &Graph,
    a: &str,
    b: &str,
    vc: VehicleClass,
    fallback: bool,
    endpoint_dir: EndpointDir,
) -> Option<LegResult> {
    let (dist, path) = graph.shortest_path(a, b)?;
    // 鶴岡国道7号方向ゲート: 新規辺を使う最短路が端点方向に反する
    // 場合は国道7号なしの準拠代替路に差し替える（TS同一）。
    let (dist, path) = if path_uses_route7(&path)
        && (endpoint_dir
            .entry_peer
            .map(|peer| !entry_dir_ok(store, Some(graph), a, &path, Some(peer), Some(vc)))
            .unwrap_or(false)
            || endpoint_dir
                .exit_peer
                .map(|peer| !exit_dir_ok(store, Some(graph), b, &path, Some(peer), Some(vc)))
                .unwrap_or(false))
    {
        route7_banned_shortest(graph, a, b)?
    } else {
        (dist, path)
    };
    // 方向判定修正: fallback の有無によらず、方向違反の leg は
    // 候補から外して次善探索に回す（違反候補を返して事後判定で
    // 全体を無回答化しない）。dir_verdict OFF時は旧意味論で
    // fallback=true のときのみ。
    if dir_filter_active(fallback) {
        if let Some(peer) = endpoint_dir.entry_peer {
            if !entry_dir_ok(store, Some(graph), a, &path, Some(peer), Some(vc)) {
                return None;
            }
        }
        if let Some(peer) = endpoint_dir.exit_peer {
            if !exit_dir_ok(store, Some(graph), b, &path, Some(peer), Some(vc)) {
                return None;
            }
        }
    }
    if graph.path_uses_restricted_pair(&path) {
        return None;
    }
    if is_direct_od_leg(endpoint_dir, a, b)
        && structural_violation(store, Some(graph), a, b, &path, fallback).is_some()
    {
        return None;
    }
    let steps = graph.path_steps(&path);
    let f = composed_route_fare(store, graph, &path, &steps, vc);
    if f.normal.is_none() {
        return None;
    }
    Some(LegResult {
        fares: f,
        dist: js_round(dist * 10.0) / 10.0,
        path,
        steps,
        entry_sign: None,
        exit_sign: None,
        rescue: true,
    })
}

pub fn proxy_edge_weight(e: &AdjEntry, vc: VehicleClass) -> f64 {
    // 代理コストは選択基準に合わせる: ETC優先時はETC料金の近似
    // （2026-12-27。現金単価のままだと特別区間等を含むETC最安
    // 候補が候補生成・kv探索の順序で後ろに回り、価格付け後の
    // ETC優先比較に届かない）、通常優先時は現金単価
    // （7e194d8 以前）。距離生成の候補枠は不変。
    let etc = etc_priority();
    if e.parts.is_empty() {
        return 0.0;
    }
    let mut v = 0.0;
    for (km, cls, _) in &e.parts {
        v += km * rate(*cls, vc, etc);
    }
    if v > 0.0 {
        v
    } else {
        e.km * rate(RateClass::Normal, vc, etc)
    }
}

// 変種グラフ（岩国辺を除いたグラフ）用の代理コスト重み。
// store.proxy_weights は通常グラフの辺順に紐付くため、変種グラフ
// では辺順がずれて使えない。graph_id ごとに登録して引く。
thread_local! {
    static PROXY_WEIGHTS_BY_GRAPH: std::cell::RefCell<HashMap<u64, std::rc::Rc<[Vec<f64>; 5]>>> =
        std::cell::RefCell::new(HashMap::new());
}

fn register_proxy_weights(graph: &Graph) {
    PROXY_WEIGHTS_BY_GRAPH.with(|c| {
        let mut cache = c.borrow_mut();
        if cache.contains_key(&graph.graph_id()) {
            return;
        }
        let mut all: [Vec<f64>; 5] = Default::default();
        for vc in VEHICLE_CLASSES {
            all[vc.idx()] = graph.weights_for(|e| proxy_edge_weight(e, vc));
        }
        cache.insert(graph.graph_id(), std::rc::Rc::new(all));
    });
}

fn registered_proxy_weights(graph: &Graph) -> Option<std::rc::Rc<[Vec<f64>; 5]>> {
    PROXY_WEIGHTS_BY_GRAPH.with(|c| c.borrow().get(&graph.graph_id()).cloned())
}

/// leg_fare は (a,b,vc,flags) の決定的関数。TS はキャッシュしないが、
/// 結果は同一なのでスレッドローカルにキャッシュする（答え不変の高速化）。
fn leg_fare(
    store: &Store,
    graph: Option<&Graph>,
    a: &str,
    b: &str,
    vc: VehicleClass,
    fare_candidates: bool,
    compliant_fallback: bool,
    // FIX70: true のときだけ FIX69 の方向フィルタ・拡張探索を行う。
    fallback: bool,
    // FIX69/FIX70: 端点方向判定と OD 相手 (peer)。
    endpoint_dir: EndpointDir,
) -> Option<std::rc::Rc<LegResult>> {
    use std::cell::RefCell;
    thread_local! {
        // FIX70: キャッシュキーに fallback と peer を含める。
        // 鶴岡国道7号方向ゲートは fallback=false でも peer に依存する
        // ため、peer は常にキーに入れる。graph_id は岩国辺を除いた
        // 変種グラフ（合成候補の岩国上限）との混線防止。
        // peer は判定区分でキー化する。leg 計算が peer に依存するのは
        // entry/exit_verdict の peer 符号（entry/exit_peer_decision の
        // 3区分で決まる。a/b がキーに含まれるため
        // entry_dir の有無は固定され、区分の合流は起きない）、
        // peer の有無、直接 OD leg かどうかだけである。
        // peer 無しは区分3として分ける。
        static LEG_CACHE: RefCell<HashMap<u64, ((Option<u64>, String, String, u8, bool, bool, bool, u8, u8, bool, bool), Option<std::rc::Rc<LegResult>>), crate::types::FxBuildHasher>> =
            RefCell::new(HashMap::default());
    }
    let entry_class: u8 = match endpoint_dir.entry_peer {
        None => 3,
        Some(peer) => match entry_peer_decision(store, graph, a, Some(peer)) {
            Some(true) => 1,
            Some(false) => 2,
            None => 0,
        },
    };
    let exit_class: u8 = match endpoint_dir.exit_peer {
        None => 3,
        Some(peer) => match exit_peer_decision(store, graph, b, Some(peer)) {
            Some(true) => 1,
            Some(false) => 2,
            None => 0,
        },
    };
    let gid = graph.map(|g| g.graph_id());
    let direct = is_direct_od_leg(endpoint_dir, a, b);
    let flags: u64 = (vc as u64)
        | (fare_candidates as u64) << 8
        | (compliant_fallback as u64) << 9
        | (fallback as u64) << 10
        | (entry_class as u64) << 11
        | (exit_class as u64) << 13
        | (direct as u64) << 15
        | (endpoint_dir.etc_only as u64) << 16;
    let h = hash_str_parts(&[a, b], gid.unwrap_or(u64::MAX) ^ flags.wrapping_mul(0x9e3779b97f4a7c15));
    if !subst_bypass() {
        if let Some(hit) = LEG_CACHE.with(|c| {
        c.borrow().get(&h).and_then(|(k, v)| {
            if k.0 == gid
                && k.1 == a
                && k.2 == b
                && k.3 == vc as u8
                && k.4 == fare_candidates
                && k.5 == compliant_fallback
                && k.6 == fallback
                && k.7 == entry_class
                && k.8 == exit_class
                && k.9 == direct
                && k.10 == endpoint_dir.etc_only
            {
                Some(v.clone())
            } else {
                None
            }
        })
        }) {
            return hit;
        }
    }
    let key = (
        gid,
        a.to_string(),
        b.to_string(),
        vc as u8,
        fare_candidates,
        compliant_fallback,
        fallback,
        entry_class,
        exit_class,
        direct,
        endpoint_dir.etc_only,
    );
    let mut result = leg_fare_uncached(
        store,
        graph,
        a,
        b,
        vc,
        fare_candidates,
        compliant_fallback,
        fallback,
        endpoint_dir,
    );
    if let Some(leg) = &mut result {
        fill_leg_signs(store, graph, leg, a, b);
    }
    let result = result.map(std::rc::Rc::new);
    if subst_bypass() {
        return result;
    }
    LEG_CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        if cache.len() >= 300_000 {
            let mut n = 0usize;
            cache.retain(|_, _| {
                n += 1;
                n % 2 == 0
            });
        }
        cache.insert(h, (key, result.clone()));
    });
    result
}

/// 双子 dedup（P4a対処段階2、TS fare.ts legFare dedupExpand 同一意味論）:
/// 初期候補に双子署名の重複がある場合だけ生成枠を倍々に広げ、k 本の
/// 相異なる署名が揃うまで深掘りする。深掘りで入った候補は p3_added
/// として既存の採用ゲートを通す。初期候補の p3_added は保持し、
/// 深掘り結果が初期署名を失う場合は初期候補を補う。
fn dedup_expand<F: FnMut(usize) -> Vec<CandidatePath>>(
    graph: &Graph,
    a: &str,
    b: &str,
    initial: Vec<CandidatePath>,
    k: usize,
    mut gen: F,
) -> Vec<CandidatePath> {
    // 先行投入候補（深川+岩国上限のみ）: 双子dedupは無効（会津坂下対策の
    // 必要性が消え、公式照合未完了のため保留）。
    let _ = &mut gen;
    return initial;
    #[allow(unreachable_code)]
    let sigs: HashSet<String> = initial
        .iter()
        .map(|c| graph.twin_signature(&c.1, a, b))
        .collect();
    if sigs.len() == initial.len() {
        return initial;
    }
    let initial_by_key: HashMap<String, bool> =
        initial.iter().map(|c| (c.1.join("\0"), c.2)).collect();
    let mut kk = k;
    let mut cur = initial.clone();
    while kk < k * 8 {
        kk *= 2;
        let deeper = gen(kk);
        let deeper_len = deeper.len();
        let mut seen: HashSet<String> = HashSet::new();
        let mut distinct: Vec<CandidatePath> = Vec::new();
        for c in deeper {
            let sig = graph.twin_signature(&c.1, a, b);
            if !seen.insert(sig) {
                continue;
            }
            let p3 = match initial_by_key.get(&c.1.join("\0")) {
                Some(&init_p3) => init_p3,
                None => true,
            };
            distinct.push((c.0, c.1, p3));
            if distinct.len() >= k {
                break;
            }
        }
        for c in &initial {
            let sig = graph.twin_signature(&c.1, a, b);
            if seen.insert(sig) {
                distinct.push(c.clone());
            }
        }
        // 初期候補は双子重複分も含め全て残す（上位集合保証、TS 同一）。
        let distinct_keys: HashSet<String> =
            distinct.iter().map(|c| c.1.join("\0")).collect();
        for c in &initial {
            if !distinct_keys.contains(&c.1.join("\0")) {
                distinct.push(c.clone());
            }
        }
        let done = seen.len() >= k || deeper_len < kk;
        cur = distinct;
        if done {
            break;
        }
    }
    cur
}

fn leg_fare_uncached(
    store: &Store,
    graph: Option<&Graph>,
    a: &str,
    b: &str,
    vc: VehicleClass,
    fare_candidates: bool,
    compliant_fallback: bool,
    fallback: bool,
    endpoint_dir: EndpointDir,
) -> Option<LegResult> {
    // 方向判定修正: fallback の有無によらず方向違反候補を除外し、
    // 次の候補を試す。dir_verdict OFF時は旧 FIX70 意味論で
    // fallback=false では方向フィルタを一切しない。ただし鶴岡
    // 国道7号方向ゲート（gate_dir_ok_path）は旧意味論でも常時
    // 適用されていたため分けて保持する。
    let gate_dir_ok_path = |path: &[String]| -> bool {
        endpoint_dir
            .entry_peer
            .map(|peer| entry_dir_ok(store, graph, a, path, Some(peer), Some(vc)))
            .unwrap_or(true)
            && endpoint_dir
                .exit_peer
                .map(|peer| exit_dir_ok(store, graph, b, path, Some(peer), Some(vc)))
                .unwrap_or(true)
    };
    let dir_ok_path = |path: &[String]| -> bool {
        !dir_filter_active(fallback) || gate_dir_ok_path(path)
    };
    if a == b {
        return Some(LegResult {
            fares: FareSet {
                normal: Some(0.0),
                etc: Some(0.0),
                midnight: Some(0.0),
                holiday: Some(0.0),
            },
            dist: 0.0,
            path: vec![a.to_string()],
            steps: Vec::new(),
            entry_sign: None,
            exit_sign: None,
            rescue: false,
        });
    }
    if let Some(pair) = store.pairs.get(a, b, vc) {
        if pair.n.is_some() || pair.e.is_some() {
            let mut path = vec![a.to_string(), b.to_string()];
            let mut dist = leg_dist_km(store, graph, a, b, pair.d);
            let mut steps: Vec<Step> = Vec::new();
            if let Some(g) = graph {
                let sp = g.shortest_path(a, b).and_then(|(d, pth)| {
                    // 鶴岡国道7号方向ゲート（表示経路、TS同一）
                    if path_uses_route7(&pth)
                        && (endpoint_dir
                            .entry_peer
                            .map(|peer| !entry_dir_ok(store, Some(g), a, &pth, Some(peer), Some(vc)))
                            .unwrap_or(false)
                            || endpoint_dir
                                .exit_peer
                                .map(|peer| !exit_dir_ok(store, Some(g), b, &pth, Some(peer), Some(vc)))
                                .unwrap_or(false))
                    {
                        route7_banned_shortest(g, a, b).or(Some((d, pth)))
                    } else {
                        Some((d, pth))
                    }
                });
                if let Some((sp_dist, sp_path)) = sp {
                    path = sp_path.clone();
                    dist = js_round(sp_dist * 10.0) / 10.0;
                    if dist <= 0.0 {
                        dist = est_dist_km(store, a, b);
                    }
                    steps = g.path_steps(&sp_path);
                }
            }
            // FIX69: 公表ペアでも端点方向に反する接近しか示せない
            // 場合は返さず、グラフ候補の代替経路を試す。
            // 物理検査: 表示経路が ns 区間等を通る場合は採用しない。
            // 構造規則A/B（直接 OD leg のみ）も同様に次善へ回す。
            if dir_ok_path(&path)
                && physical_ok(graph, &path)
                && !(is_direct_od_leg(endpoint_dir, a, b)
                    && structural_violation(store, graph, a, b, &path, fallback).is_some())
            {
                return Some(LegResult {
                    fares: FareSet {
                        normal: pair.n,
                        etc: pair.e,
                        midnight: pair.m,
                        holiday: pair.h,
                    },
                    dist,
                    path,
                    steps,
                    entry_sign: None,
                    exit_sign: None,
                rescue: false,
                });
            }
        }
    }
    let graph = graph?;
    let _t = std::time::Instant::now();
    let dist_cands = dedup_expand(
        graph,
        a,
        b,
        graph.candidate_paths(a, b, 5, 2.0, None, None),
        5,
        |kk| graph.candidate_paths(a, b, kk, 2.0, None, None),
    );
    stats::add(6, _t.elapsed().as_nanos());
    if dist_cands.is_empty() {
        if compliant_fallback {
            if let Some(fb) = compliant_shortest_leg(store, graph, a, b, vc, fallback, endpoint_dir) {
                if physical_ok(Some(graph), &fb.path) {
                    return Some(fb);
                }
            }
        }
        return None;
    }
    let mut candidates = dist_cands.clone();
    if fare_candidates {
        // 変種グラフ（岩国上限）では登録済みの辺順対応重みを使う。
        let registered_weights =
            if store.graph.as_ref().map(|g| g.graph_id()) == Some(graph.graph_id()) {
                None
            } else {
                registered_proxy_weights(graph)
            };
        let weights: Option<&[f64]> = match &registered_weights {
            Some(w) => Some(&w[vc.idx()]),
            None => store
                .proxy_weights
                .as_ref()
                .map(|w| w[vc.idx()].as_slice()),
        };
        let weight_key = format!("proxy:{}", vc.name());
        let mut by_path: HashMap<String, usize> = candidates
            .iter()
            .enumerate()
            .map(|(i, c)| (c.1.join("\0"), i))
            .collect();
        let _t = std::time::Instant::now();
        let proxy_cands = dedup_expand(
            graph,
            a,
            b,
            graph.candidate_paths(a, b, 10, 1.5, weights, Some(&weight_key)),
            10,
            |kk| {
                graph.candidate_paths(a, b, kk, 1.5, weights, Some(&weight_key))
            },
        );
        stats::add(6, _t.elapsed().as_nanos());
        for c in proxy_cands {
            if candidates.len() >= 16 {
                break;
            }
            let key = c.1.join("\0");
            if let Some(&i) = by_path.get(&key) {
                // P3ゲート: 距離生成では追加でも代理生成の従来候補に
                // あった経路は追加扱いにしない（TS 同一）。
                if candidates[i].2 && !c.2 {
                    candidates[i].2 = false;
                }
                continue;
            }
            by_path.insert(key, candidates.len());
            candidates.push((graph.path_distance(&c.1), c.1, c.2));
        }
    }
    // P3採用ゲート（互換ルール負債、TS fare.ts legFare と同一意味論）:
    // P3 和集合で増えた候補（p3_added）は、従来候補の最安を置き換える
    // 場合に限り、第一基準（ETC優先時はETC、通常優先時は通常）が
    // 厳密に安く、他の3スロットのどれも上がらず null 化せず、
    // 端点方向が事後判定と同じ規則で違反でないときだけ採用する。
    // 従来候補が価格付けできない場合は方向適合の追加候補から
    // 現行基準で選ぶ。外す条件は TS 参照。
    // priced: (fares, cand, gate_dir_ok)
    let mut priced: Vec<(FareSet, CandidatePath, bool)> = Vec::new();
    // 制限準拠最短路で生成した候補の経路（救済候補として印を付ける）
    let mut compliant_path: Option<Vec<String>> = None;
    let mut best: Option<(FareSet, CandidatePath)> = None;
    let mut saw_dir_invalid = false;
    let select_best = |priced: &[(FareSet, CandidatePath, bool)]| -> Option<(FareSet, CandidatePath)> {
        let mut old_best: Option<&(FareSet, CandidatePath, bool)> = None;
        for p in priced {
            if p.1.2 {
                continue;
            }
            let better = match old_best {
                None => true,
                Some(ob) => leg_candidate_better(&p.0, p.1.0, &ob.0, ob.1.0),
            };
            if better {
                old_best = Some(p);
            }
        }
        let eligible = |p: &(FareSet, CandidatePath, bool)| -> bool {
            if !p.1.2 {
                return true;
            }
            if !p.2 {
                return false;
            }
            let ob = match old_best {
                None => return true,
                Some(ob) => ob,
            };
            // 第一基準が厳密に安いこと。ETC優先時はETC（従来候補の
            // ETCが null で追加候補にETCがある場合も厳密な改善）、
            // 通常優先時（旧意味論）は通常料金。守るスロットは
            // 第一基準以外の3スロット。
            let (primary_old, primary_new, guarded) = if etc_priority()
                || (normal_pool_fix() && ETC_ONLY_SELECT.with(|c| c.get()))
            {
                (
                    ob.0.etc,
                    p.0.etc,
                    [
                        (ob.0.normal, p.0.normal),
                        (ob.0.midnight, p.0.midnight),
                        (ob.0.holiday, p.0.holiday),
                    ],
                )
            } else {
                (
                    ob.0.normal,
                    p.0.normal,
                    [
                        (ob.0.etc, p.0.etc),
                        (ob.0.midnight, p.0.midnight),
                        (ob.0.holiday, p.0.holiday),
                    ],
                )
            };
            let primary_strictly_cheaper = match (primary_old, primary_new) {
                (Some(o), Some(n)) => n < o,
                (None, Some(_)) => true,
                _ => false,
            };
            if !primary_strictly_cheaper {
                return false;
            }
            // 他スロットの増加は、第一基準の改善額以内なら許容する。
            // 深夜枠+10円で通常-300円の候補を弾くような、改善より
            // 小さい他枠悪化による候補消失を防ぐ（null化は従来どおり
            // 不可。第一基準がnull→有値の場合は改善額が定まらない
            // ため従来どおり増加不可）。
            let improvement = match (primary_old, primary_new) {
                (Some(o), Some(n)) => o - n,
                _ => 0.0,
            };
            for (ov, nv) in guarded {
                if let Some(ov) = ov {
                    match nv {
                        None => return false,
                        Some(nv) if nv > ov + improvement => return false,
                        _ => {}
                    }
                }
            }
            true
        };
        let mut best: Option<&(FareSet, CandidatePath, bool)> = None;
        for p in priced {
            if !eligible(p) {
                continue;
            }
            let better = match best {
                None => true,
                Some(bp) => leg_candidate_better(&p.0, p.1.0, &bp.0, bp.1.0),
            };
            if better {
                best = Some(p);
            }
        }
        best.map(|p| (p.0.clone(), p.1.clone()))
    };
    let price_candidates = |cands: &[CandidatePath],
                                priced: &mut Vec<(FareSet, CandidatePath, bool)>,
                                best: &mut Option<(FareSet, CandidatePath)>,
                                saw_dir_invalid: &mut bool| {
        for cand in cands {
            // 物理検査: 再訪・即時Uターン・ns区間を含む候補は除外する。
            if !physical_ok(Some(graph), &cand.1) {
                if debug_leg(a, b) {
                    eprintln!("LEGDBG {a}->{b} reject physical dist={} path={:?}", cand.0, cand.1);
                }
                continue;
            }
            // FIX69: 端点方向に反する候補は除外し、次の候補を試す。
            // 鶴岡国道7号方向ゲートは dir_verdict OFF・fallback=false
            // でも常時適用する（旧意味論）。
            if !dir_ok_path(&cand.1)
                || (path_uses_route7(&cand.1) && !gate_dir_ok_path(&cand.1))
            {
                if debug_leg(a, b) {
                    eprintln!(
                        "LEGDBG {a}->{b} reject dir entry={:?} exit={:?} dist={} path={:?}",
                        endpoint_dir.entry_peer.map(|peer| entry_verdict(store, Some(graph), a, &cand.1, Some(peer), Some(vc))),
                        endpoint_dir.exit_peer.map(|peer| exit_verdict(store, Some(graph), b, &cand.1, Some(peer), Some(vc))),
                        cand.0, cand.1
                    );
                }
                *saw_dir_invalid = true;
                continue;
            }
            // 構造規則A/B: 直接 OD leg の候補は旅程端点に対して
            // 判定し、違反候補を除外して次善候補を選ぶ。
            // dir 判定と分岐処理が同一（saw_dir_invalid を立てて除外）
            // のため、安い dir 判定を先に行っても結果は不変。
            if is_direct_od_leg(endpoint_dir, a, b)
                && structural_violation(store, Some(graph), a, b, &cand.1, fallback).is_some()
            {
                if debug_leg(a, b) {
                    eprintln!("LEGDBG {a}->{b} reject structural {:?} dist={} path={:?}", structural_violation(store, Some(graph), a, b, &cand.1, fallback), cand.0, cand.1);
                }
                *saw_dir_invalid = true;
                continue;
            }
            let steps = graph.path_steps(&cand.1);
            let _t = std::time::Instant::now();
            let f = composed_route_fare(store, graph, &cand.1, &steps, vc);
            stats::add(7, _t.elapsed().as_nanos());
            if f.normal.is_none() {
                if debug_leg(a, b) {
                    eprintln!("LEGDBG {a}->{b} reject normal-none fares={:?} dist={} path={:?}", f, cand.0, cand.1);
                }
                continue;
            }
            if debug_leg(a, b) {
                eprintln!("LEGDBG {a}->{b} priced fares={:?} dist={} p3={} path={:?}", f, cand.0, cand.2, cand.1);
            }
            // gate_dir_ok は P3採用ゲートの方向条件。dir_verdict ON
            // 時は dir_ok_path 通過済みで常に true、OFF・
            // fallback=false 時はゲート判定そのもの（旧意味論）。
            priced.push((f, cand.clone(), gate_dir_ok_path(&cand.1)));
        }
        *best = select_best(priced);
    };
    price_candidates(&candidates, &mut priced, &mut best, &mut saw_dir_invalid);
    // 方向判定修正: 方向違反で候補が枯渇した場合は fallback の
    // 有無によらず候補枠拡大・禁止辺最短路で次善を探す
    // （失敗時に限るため既存回答には影響しない）。
    // dir_verdict OFF時は旧意味論で fallback=true のときのみ。
    if best.is_none() && saw_dir_invalid && dir_filter_active(fallback) {
        // FIX69: 方向可の候補が通常枠に入っていない場合は、失敗時に
        // 限り候補枠を広げて代替経路を探す。
        let seen: HashSet<String> = candidates.iter().map(|c| c.1.join("\0")).collect();
        let extra: Vec<CandidatePath> = graph
            .candidate_paths(a, b, 20, 3.0, None, None)
            .into_iter()
            .filter(|c| !seen.contains(&c.1.join("\0")))
            .collect();
        if !extra.is_empty() {
            price_candidates(&extra, &mut priced, &mut best, &mut saw_dir_invalid);
        }
        if best.is_none() {
            // FIX69: 候補枠の拡大でも入らない場合は、端点方向に反する
            // 最初/最後の辺を禁止した最短路を直接構成する。
            let mut banned: HashSet<String> = HashSet::new();
            if endpoint_dir.entry_peer.is_some() {
                if let Some(dir) = node_meta(store, a).and_then(|m| m.entry_dir) {
                    if let Some(entries) = graph.adj.get(a) {
                        for e in entries {
                            let sign = endpoint_strong_sign(store, Some(graph), a, &e.to, true)
                                .or_else(|| ord_sign_of(store, a, &e.to));
                            if let Some(sign) = sign {
                                if sign != 0 && sign as f64 != dir {
                                    banned.insert(format!("{a}\0{}", e.to));
                                }
                            }
                        }
                    }
                }
            }
            if endpoint_dir.exit_peer.is_some() {
                if let Some(dir) = node_meta(store, b).and_then(|m| m.exit_dir) {
                    for (u, entries) in &graph.adj {
                        for e in entries {
                            if e.to != b {
                                continue;
                            }
                            let sign = endpoint_strong_sign(store, Some(graph), b, u, false)
                                .or_else(|| ord_sign_of(store, u, b));
                            if let Some(sign) = sign {
                                if sign != 0 && sign as f64 != dir {
                                    banned.insert(format!("{u}\0{b}"));
                                }
                            }
                        }
                    }
                }
            }
            if !banned.is_empty() {
                // fix_chiba_cluster: 禁止辺最短路が restricted pair に
                // 触れる場合に None で諦めず、制限準拠の次善最短路を
                // 使う。千葉東発→三陸道型では、出口方向に反する最終辺を
                // 禁止した最短路が千葉東-大宮-千葉東JCT（restricted
                // pair）経由の北回りになり None 化し、南回り→東関東→
                // 圏央道北回りの合法経路が生成されなかった（無回答化29件）。
                // leg_union フラグ下・直接OD legでのみ有効化する。
                // 合成の部分legで準拠長経路を返すと、安いチェーン候補を
                // 押しのけて値上げになる型があった（山田→下総 ordinary
                // 2,090円→7,110円、クラスタ測定で確認）。
                // 千葉東発着に限定する: 一般の直接legで準拠長経路を
                // 返すと、端点方向の符号判定が逆の leg（塩沢石打→鶴岡
                // ordinary 4,340円/267.3km→10,400円/513.7km、標本測定）
                // で安いチェーン候補を押しのける。
                let use_compliant = crate::flags::flags().leg_union
                    && is_direct_od_leg(endpoint_dir, a, b)
                    && (a == "FUTTSU_TATEYAMA-01" || b == "FUTTSU_TATEYAMA-01");
                let sp = if use_compliant {
                    graph.shortest_path_banned_edges_compliant(a, b, &banned)
                } else {
                    graph.shortest_path_banned_edges(a, b, &banned)
                };
                if let Some(sp) = sp {
                    // 準拠候補が最終段 detour_guard_revived で必ず
                    // 落ちる形（復活候補かつ直線2倍以上・差50km以上）
                    // なら採用しない。採用すると直接leg回答として
                    // 合成・チェーン段を押しのけた上で最終ガードで
                    // 無回答化する（千葉東→みえ朝日 ordinary:
                    // 準拠候補662.3km/15,540円が合成回答524.5km/
                    // 14,960円を押しのけて無回答化、2027-01-01）。
                    // 落としても最終結果は無回答か合成段の回答で、
                    // ガードON条件では悪化しない。直線2.5倍以上は
                    // detour_compare の合成比較機会があるため触らない。
                    let straight = straight_dist_km(store, a, b);
                    let sp_dist = js_round(sp.0 * 10.0) / 10.0;
                    let guard_doomed = use_compliant
                        && crate::flags::flags().detour_guard_revived
                        && straight > 0.0
                        && sp_dist >= straight * 2.0
                        && sp_dist < straight * 2.5
                        && sp_dist - straight >= 50.0
                        && revived_by_weakscan(store, Some(graph), a, b, &sp.1, Some(vc));
                    if !guard_doomed && dir_ok_path(&sp.1) {
                        if use_compliant {
                            compliant_path = Some(sp.1.clone());
                        }
                        price_candidates(
                            &[(sp.0, sp.1, false)],
                            &mut priced,
                            &mut best,
                            &mut saw_dir_invalid,
                        );
                    }
                }
            }
        }
    }
    // ETC16: ETC専用端点ODで初期候補が岩国区間または山口南―湯田
    // 辺を使う場合、その辺を禁止した生成を和集合する（TS fare.ts
    // legFare 同一意味論。追加候補は p3_added として既存採用ゲート
    // を通し、従来回答が無い場合は発動しない）。
    // 先行投入候補: ETC16対処は山口解除と一緒に移すため無効。
    if false
        && fare_candidates
        && endpoint_dir.entry_peer.is_some()
        && endpoint_dir.exit_peer.is_some()
        && endpoint_dir.etc_only
        && best.is_some()
    {
        let iwakuni = graph.iwakuni_banned_edges();
        let uses_banned = |path: &[String]| -> bool {
            path.windows(2).any(|w| {
                let key = format!("{}\0{}", w[0], w[1]);
                iwakuni.contains(&key)
                    || key == "TWN-YAMAGUCHI-09\0TWN-YAMAGUCHI-19"
                    || key == "TWN-YAMAGUCHI-19\0TWN-YAMAGUCHI-09"
            })
        };
        if candidates.iter().any(|c| uses_banned(&c.1)) {
            let mut banned: Vec<String> = Vec::new();
            for key in iwakuni.iter() {
                if let Some(sep) = key.find('\0') {
                    let (u, v) = (&key[..sep], &key[sep + 1..]);
                    let ek = if u < v {
                        key.clone()
                    } else {
                        format!("{v}\0{u}")
                    };
                    if !banned.contains(&ek) {
                        banned.push(ek);
                    }
                }
            }
            banned.push("TWN-YAMAGUCHI-09\0TWN-YAMAGUCHI-19".to_string());
            let registered_weights =
            if store.graph.as_ref().map(|g| g.graph_id()) == Some(graph.graph_id()) {
                None
            } else {
                registered_proxy_weights(graph)
            };
            let weights: Option<&[f64]> = match &registered_weights {
                Some(w) => Some(&w[vc.idx()]),
                None => store
                    .proxy_weights
                    .as_ref()
                    .map(|w| w[vc.idx()].as_slice()),
            };
            let weight_key = format!("proxy:{}", vc.name());
            let banned_dist = dedup_expand(
                graph,
                a,
                b,
                graph.candidate_paths_banned(a, b, 5, 2.0, None, None, &banned),
                5,
                |kk| graph.candidate_paths_banned(a, b, kk, 2.0, None, None, &banned),
            );
            let banned_proxy = dedup_expand(
                graph,
                a,
                b,
                graph.candidate_paths_banned(
                    a,
                    b,
                    10,
                    1.5,
                    weights,
                    Some(&weight_key),
                    &banned,
                ),
                10,
                |kk| {
                    graph.candidate_paths_banned(
                        a,
                        b,
                        kk,
                        1.5,
                        weights,
                        Some(&weight_key),
                        &banned,
                    )
                },
            );
            let mut seen: HashSet<String> =
                candidates.iter().map(|c| c.1.join("\0")).collect();
            let mut extra: Vec<CandidatePath> = Vec::new();
            for c in banned_dist.into_iter().chain(banned_proxy.into_iter()) {
                if !seen.insert(c.1.join("\0")) {
                    continue;
                }
                extra.push((graph.path_distance(&c.1), c.1, true));
                if extra.len() >= 16 {
                    break;
                }
            }
            if !extra.is_empty() {
                price_candidates(&extra, &mut priced, &mut best, &mut saw_dir_invalid);
            }
        }
    }
    // leg_union（2026-12-31 山田24・値上げ561是正）: 京葉+千葉東金
    // クラスタに触れる leg で候補生成を和集合する。本線辺追加で
    // leg最短経路表現が北回りに切り替わり、南回りの安い候補が
    // Yen 枠（距離5・代理10）から落ちた候補枯渇への対処。
    // 生成は (1) 枠拡大（距離20・代理30） (2) 現行最良経路の
    // クラスタ辺を1本ずつ禁止した再生成（南/北の両保持）。
    // 追加候補は p3_added として既存採用ゲート（第一基準が厳密に
    // 安く他スロット不上昇・方向適合）を通し、価格付け段階で
    // restricted pair・方向・物理検査を候補ごとに効かせる。
    // 無条件和集合だと千葉東898是正（大宮Uターン型）が戻るため、
    // ゲートと検査は外さない。範囲はクラスタ発着（上限473,638件）
    // に限る測定用フラグ。
    // fix_chiba_cluster (2026-12-31): best が無い leg でも発動する。
    // 千葉東発着無回答化29件は直接 leg の候補が全て方向棄却され
    // best=None のまま leg_union が発動せず、南回り→東関東→圏央道
    // 北回りの合法候補が生成されなかった。追加候補は従来どおり
    // p3_added ゲート（best=None 時は許容）・方向・物理・restricted
    // pair 検査を通る。
    // best=None での発動は千葉東発着legに限る（無回答化29件は全て
    // 千葉東発着）。一般の best=None leg で発動させると、部分legの
    // 長経路候補が安いチェーンを押しのける値上げ型が出た。
    if crate::flags::flags().leg_union
        && fare_candidates
        && (best.is_some() || a == "FUTTSU_TATEYAMA-01" || b == "FUTTSU_TATEYAMA-01")
    {
        let cluster_route = |id: &str| -> bool {
            node_meta(store, id)
                .map(|m| m.route == "CHIBA_TOGANE" || m.route == "KEIYO")
                .unwrap_or(false)
        };
        let touches_cluster = cluster_route(a)
            || cluster_route(b)
            || candidates
                .iter()
                .any(|c| c.1.iter().any(|id| cluster_route(id)));
        if touches_cluster {
            let registered_weights =
                if store.graph.as_ref().map(|g| g.graph_id()) == Some(graph.graph_id()) {
                    None
                } else {
                    registered_proxy_weights(graph)
                };
            let weights: Option<&[f64]> = match &registered_weights {
                Some(w) => Some(&w[vc.idx()]),
                None => store
                    .proxy_weights
                    .as_ref()
                    .map(|w| w[vc.idx()].as_slice()),
            };
            let weight_key = format!("proxy:{}", vc.name());
            let mut seen: HashSet<String> =
                candidates.iter().map(|c| c.1.join("\0")).collect();
            for p in &priced {
                seen.insert(p.1.1.join("\0"));
            }
            // 候補源（禁止辺ごとの再生成・枠拡大）を集め、extra上限
            // 80件へは源ごとのラウンドロビンで入れる。先着順だと
            // 禁止辺再生成の近重複候補（遠方の微差）が上限を埋め、
            // 枠拡大候補（距離15・代理20）が1件も入らず、旧候補が
            // 消える型が出た（千葉東金着の上限超過型の主成分）。
            // ラウンドロビンなら各源の先頭候補が必ず入り、多様性が
            // 保たれる。上限は40→80件（標本で上限内回復が増え、
            // 160件では追加回復なし。計算コストは報告書参照）。
            let mut extra_sources: Vec<Vec<CandidatePath>> = Vec::new();
            // fix_chiba_cluster: 禁止辺再生成を枠拡大より先に行い、
            // 優先辺（大宮⇔千葉東JCT 新辺、京葉道西進辺）を必ず含める。
            // 従来は枠拡大で extra 上限40が埋まり、現行最良経路の
            // 先頭4辺（千葉東金道内）しか禁止されず、京葉西進を
            // 禁止して東関東道経由を強制する生成が起きなかった。
            {
                let mut banned_keys: Vec<String> = Vec::new();
                let mut push_key = |u: &str, v: &str, banned_keys: &mut Vec<String>| {
                    let key = if u < v {
                        format!("{u}\0{v}")
                    } else {
                        format!("{v}\0{u}")
                    };
                    if !banned_keys.contains(&key) {
                        banned_keys.push(key);
                    }
                };
                // 優先辺: (1) 大宮⇔千葉東JCT（追加辺。禁止で旧グラフ
                // 候補を復活） (2) 京葉道西進辺（禁止で貝塚から東関東道
                // 北上を強制）。生成コストを抑えるため、現行最良経路が
                // 実際に使う優先辺だけを禁止する（best=None の場合は
                // 全優先辺）。秋田→市原鶴舞型は最良経路が大宮⇔JCT辺を
                // 使うため (1) で南回り候補が復活する。
                let priority: [(&str, &str); 4] = [
                    ("FUTTSU_TATEYAMA-02", "KEIYO-14"),
                    ("KEIYO-13", "KEIYO-12"),
                    ("KEIYO-14", "KEIYO-13"),
                    ("KEIYO-12", "KEIYO-11"),
                ];
                match &best {
                    None => {
                        for (u, v) in priority {
                            push_key(u, v, &mut banned_keys);
                        }
                    }
                    // 優先辺禁止は直接OD legのみ（部分legでは従来の
                    // クラスタ辺禁止のみ。市原鶴舞型の悪化回避）。
                    Some((_, best_cand)) if is_direct_od_leg(endpoint_dir, a, b) => {
                        for (u, v) in priority {
                            if best_cand
                                .1
                                .windows(2)
                                .any(|w| (w[0] == u && w[1] == v) || (w[0] == v && w[1] == u))
                            {
                                push_key(u, v, &mut banned_keys);
                            }
                        }
                    }
                    Some(_) => {}
                }
                // (3) 現行最良経路のクラスタ辺（最大4本まで、従来どおり）
                if let Some((_, best_cand)) = &best {
                    let mut n_best = 0usize;
                    for w in best_cand.1.windows(2) {
                        if !(cluster_route(&w[0]) || cluster_route(&w[1])) {
                            continue;
                        }
                        push_key(&w[0], &w[1], &mut banned_keys);
                        n_best += 1;
                        if n_best >= 4 {
                            break;
                        }
                    }
                }
                for key in &banned_keys {
                    extra_sources.push(graph.candidate_paths_banned(
                        a,
                        b,
                        5,
                        2.0,
                        None,
                        None,
                        std::slice::from_ref(key),
                    ));
                    extra_sources.push(graph.candidate_paths_banned(
                        a,
                        b,
                        10,
                        1.5,
                        weights,
                        Some(&weight_key),
                        std::slice::from_ref(key),
                    ));
                }
            }
            extra_sources.push(graph.candidate_paths(a, b, 15, 2.0, None, None));
            extra_sources.push(
                graph.candidate_paths(a, b, 20, 1.5, weights, Some(&weight_key)),
            );
            let mut extra: Vec<CandidatePath> = Vec::new();
            let mut round = 0usize;
            while extra.len() < 80 {
                let mut progressed = false;
                for src in &extra_sources {
                    if extra.len() >= 80 {
                        break;
                    }
                    if let Some(c) = src.get(round) {
                        progressed = true;
                        if seen.insert(c.1.join("\0")) {
                            extra.push((graph.path_distance(&c.1), c.1.clone(), true));
                        }
                    }
                }
                if !progressed {
                    break;
                }
                round += 1;
            }
            if !extra.is_empty() {
                price_candidates(&extra, &mut priced, &mut best, &mut saw_dir_invalid);
            }
        }
    }
    let (mut fares, cand) = match best {
        Some(b) => b,
        None => {
            if compliant_fallback {
                if let Some(fb) = compliant_shortest_leg(store, graph, a, b, vc, fallback, endpoint_dir) {
                    if physical_ok(Some(graph), &fb.path) {
                        return Some(fb);
                    }
                }
            }
            return None;
        }
    };
    // 岩国上限（P4a対処段階3、TS fare.ts legFare 同一意味論）:
    // 公式の複数経路特例。選択経路が広島岩国道路区間を含む場合、
    // 岩国辺を禁止した制限準拠最短路を価格付けし、最短距離の2倍
    // 以内かつ端点方向適合ならスロットごとに安い方で上限する。
    // 表示経路・距離は選択経路のまま。直接 OD leg のみ。
    if fare_candidates
        && endpoint_dir.entry_peer.is_some()
        && endpoint_dir.exit_peer.is_some()
        && overlaps_iwakuni(&graph.path_steps(&cand.1))
    {
        let banned = graph.iwakuni_banned_edges();
        if let (Some((alt_dist, alt_path)), Some((shortest_dist, _))) = (
            graph.shortest_path_banned_edges_compliant(a, b, &banned),
            graph.shortest_path(a, b),
        ) {
            if alt_dist <= 2.0 * shortest_dist + 1e-9 && gate_dir_ok_path(&alt_path) {
                let alt_steps = graph.path_steps(&alt_path);
                let alt_fares = composed_route_fare(store, graph, &alt_path, &alt_steps, vc);
                if alt_fares.normal.is_some() {
                    for (cur, cap) in [
                        (&mut fares.normal, alt_fares.normal),
                        (&mut fares.etc, alt_fares.etc),
                        (&mut fares.midnight, alt_fares.midnight),
                        (&mut fares.holiday, alt_fares.holiday),
                    ] {
                        if let (Some(c), Some(cap)) = (*cur, cap) {
                            if cap < c {
                                *cur = Some(cap);
                            }
                        }
                    }
                }
            }
        }
    }
    Some(LegResult {
        fares,
        dist: js_round(cand.0 * 10.0) / 10.0,
        path: cand.1.clone(),
        steps: graph.path_steps(&cand.1),
        entry_sign: None,
        exit_sign: None,
        rescue: compliant_path.as_ref().map(|cp| cp == &cand.1).unwrap_or(false),
    })
}

#[derive(Clone)]
struct CompLeg {
    leg: std::rc::Rc<LegResult>,
    from: String,
    to: String,
    flat_net: Option<String>,
    pair_net: Option<String>,
    portal: bool,
    // leg 本体は Rc 共有のため符号は CompLeg 側に持つ
    // （fill_leg_signs で埋める。値は従来 leg.entry/exit_sign と同一）。
    entry_sign: Option<i64>,
    exit_sign: Option<i64>,
}

impl CompLeg {
    fn new(leg: std::rc::Rc<LegResult>, from: &str, to: &str) -> CompLeg {
        CompLeg {
            entry_sign: leg.entry_sign,
            exit_sign: leg.exit_sign,
            leg,
            from: from.to_string(),
            to: to.to_string(),
            flat_net: None,
            pair_net: None,
            portal: false,
        }
    }
}

struct CompResult {
    fares: FareSet,
    dist: f64,
    path: Vec<String>,
    legs: Vec<CompLeg>,
}

fn kv_only_leg(
    store: &Store,
    graph: Option<&Graph>,
    a: &str,
    b: &str,
    vc: VehicleClass,
) -> Option<LegResult> {
    if a == b {
        return Some(LegResult {
            fares: FareSet {
                normal: Some(0.0),
                etc: Some(0.0),
                midnight: Some(0.0),
                holiday: Some(0.0),
            },
            dist: 0.0,
            path: vec![a.to_string()],
            steps: Vec::new(),
            entry_sign: None,
            exit_sign: None,
            rescue: false,
        });
    }
    let pair = store.pairs.get(a, b, vc)?;
    if pair.n.is_none() && pair.e.is_none() {
        return None;
    }
    let mut leg = LegResult {
        fares: FareSet {
            normal: pair.n,
            etc: pair.e,
            midnight: pair.m,
            holiday: pair.h,
        },
        dist: leg_dist_km(store, graph, a, b, pair.d),
        path: vec![a.to_string(), b.to_string()],
        steps: Vec::new(),
        entry_sign: None,
        exit_sign: None,
        rescue: false,
    };
    fill_leg_signs(store, graph, &mut leg, a, b);
    Some(leg)
}

/// 探索コストに使う料金スロット。選択基準はETC優先だが、探索は
/// 予算・剪定で不完全なため両モードを実行し、結果を選択基準
/// （ETC→通常→距離）で比較する（compose_across_regions /
/// compose_kv_chain 共通）。
#[derive(Clone, Copy, PartialEq)]
enum ComposeMode {
    Normal,
    Etc,
}

struct Budget {
    evals: i64,
    max_evals: i64,
    pops: i64,
    max_pops: i64,
}

/// LegEvaluator キャッシュの compose_run 間共有。
/// leg 値は (u, v, allow_graph_legs) の決定的関数で、mode・
/// multi_state・budget 上限には依存しない（trip_from/to・vc・
/// fallback は compose_across_regions 内で固定。pair_nets_of も
/// from/to のみで決まる）。よって allow_graph_legs ごとに共有できる。
/// ただし budget.evals の消費は従来どおり各 run の初回接触時に
/// 加算し、超過で返した None は共有せず run 内のみに留める
/// （予算の大きい後段 run が同じ leg を計算できるため）。
#[derive(Clone)]
struct SharedLeg {
    result: Option<CompLeg>,
    /// 初回計算時に消費した budget.evals（0 or 1）。
    eval_cost: i64,
}

#[derive(Default)]
struct LegCaches {
    /// allow_graph_legs=false（light）
    kv: HashMap<String, SharedLeg, crate::types::FxBuildHasher>,
    /// allow_graph_legs=true（heavy / multi / 予算拡大再試行）
    graph: HashMap<String, SharedLeg, crate::types::FxBuildHasher>,
}


/// P5発火判定のポータル近接ネット: 直線50km以内のポータル端点が
/// 属するペアネット集合（設計C-1、sim sample3 と同一定義）。
fn portal_near_nets(store: &Store, id: &str) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    let fixed = match store.meta.fixed.as_ref() {
        Some(f) => f,
        None => return out,
    };
    if let Some(portals) = &fixed.portals {
        for p in portals {
            for (x, y) in [(&p.a, &p.b), (&p.b, &p.a)] {
                if straight_dist_km(store, id, x) <= 50.0 {
                    for node in [x, y] {
                        if let Some(nets) = store.route_info.pair_nets_by_node.get(node.as_str()) {
                            for n in nets {
                                out.insert(n.clone());
                            }
                        }
                    }
                }
            }
        }
    }
    out
}


/// P5採用の端点方向: 全体path判定がUnknownでも、最初/最後の
/// 非ポータルlegの進入・退出符号が端点方向と一致すれば確定OK。
/// 符号が無い・一致しない場合はUnknown/Violationとして不採用側。
fn comp_entry_ok(store: &Store, graph: Option<&Graph>, from: &str, to: &str, comp: &CompResult, vc: VehicleClass) -> bool {
    match entry_verdict(store, graph, from, &comp.path, Some(to), Some(vc)) {
        DirVerdict::Ok => true,
        DirVerdict::Violation => false,
        DirVerdict::Unknown => {
            let dir = match node_meta(store, from).and_then(|m| m.entry_dir) {
                Some(d) => d,
                None => return true,
            };
            if let Some(sign) = comp
                .legs
                .iter()
                .find(|l| !l.portal)
                .and_then(|l| l.entry_sign)
            {
                return sign as f64 == dir;
            }
            // ペアleg（経路が両端のみ）はグラフ最短路で展開して
            // 入口符号を確定する。restricted pair・ns除外済みの
            // グラフなので、千葉東→木更津金田は東回りで展開される。
            match (graph, comp.legs.iter().find(|l| !l.portal)) {
                (Some(g), Some(leg)) => match g.shortest_path(from, &leg.to) {
                    Some((_, path)) => {
                        entry_verdict(store, graph, from, &path, Some(to), Some(vc))
                            == DirVerdict::Ok
                    }
                    None => false,
                },
                _ => false,
            }
        }
    }
}

fn comp_exit_ok(store: &Store, graph: Option<&Graph>, from: &str, to: &str, comp: &CompResult, vc: VehicleClass) -> bool {
    match exit_verdict(store, graph, to, &comp.path, Some(from), Some(vc)) {
        DirVerdict::Ok => true,
        DirVerdict::Violation => false,
        DirVerdict::Unknown => {
            let dir = match node_meta(store, to).and_then(|m| m.exit_dir) {
                Some(d) => d,
                None => return true,
            };
            if let Some(sign) = comp
                .legs
                .iter()
                .rev()
                .find(|l| !l.portal)
                .and_then(|l| l.exit_sign)
            {
                return sign as f64 == dir;
            }
            match (graph, comp.legs.iter().rev().find(|l| !l.portal)) {
                (Some(g), Some(leg)) => match g.shortest_path(&leg.from, to) {
                    Some((_, path)) => {
                        exit_verdict(store, graph, to, &path, Some(from), Some(vc))
                            == DirVerdict::Ok
                    }
                    None => false,
                },
                _ => false,
            }
        }
    }
}

fn detour_compare_trigger(store: &Store, from: &str, to: &str, dist: f64) -> bool {
    let straight = straight_dist_km(store, from, to);
    if straight <= 0.0 || dist / straight <= 2.5 || dist - straight <= 60.0 {
        return false;
    }
    let a = portal_near_nets(store, from);
    if a.is_empty() {
        return false;
    }
    portal_near_nets(store, to).iter().any(|n| a.contains(n))
}

fn compose_across_regions(
    store: &Store,
    graph: Option<&Graph>,
    from: &str,
    to: &str,
    vc: VehicleClass,
    allow_multi: bool,
    fallback: bool,
) -> Option<CompResult> {
    compose_across_regions_cmp(store, graph, from, to, vc, allow_multi, fallback, None)
}

/// compare_dist: P5大回り合成比較。Some((グラフ解距離, グラフ解通常料金)) のとき同一
/// グラフ成分でも合成を評価し、mate絞り込みを楕円方式に替える。
fn compose_across_regions_cmp(
    store: &Store,
    graph: Option<&Graph>,
    from: &str,
    to: &str,
    vc: VehicleClass,
    allow_multi: bool,
    fallback: bool,
    compare_dist: Option<(f64, f64)>,
) -> Option<CompResult> {
    let terminal_nets = &store.statics.terminal_nets;
    // leg キャッシュは両モード・全段（light/heavy/multi/再試行）で共有する。
    let mut leg_caches = LegCaches::default();
    let run_mode = |mode: ComposeMode, leg_caches: &mut LegCaches| -> Option<CompResult> {
        // leg_union: P5比較合成では予算を広げる。千葉東→東京型は
        // 安いポータルlegが pops 予算を食い、アクアライン合成
        // （通常料金では中位）に届かなかった。
        let union_budget = crate::flags::flags().leg_union && compare_dist.is_some();
        let light = compose_run(
            store,
            graph,
            from,
            to,
            vc,
            mode,
            false,
            &mut Budget {
                evals: 0,
                max_evals: 0,
                pops: 0,
                max_pops: if union_budget { 96 } else { 40 },
            },
            false,
            fallback,
            leg_caches,
            compare_dist,
        );
        let light_uses_terminal_net = match &light {
            Some(l) => l
                .legs
                .iter()
                .any(|leg| leg.pair_net.as_ref().map(|n| terminal_nets.contains_key(n)).unwrap_or(false)),
            None => false,
        };
        let mut heavy_budget = if union_budget {
            Budget { evals: 0, max_evals: 96, pops: 0, max_pops: 96 }
        } else if light.is_some() {
            Budget {
                evals: 0,
                max_evals: if light_uses_terminal_net { 48 } else { 16 },
                pops: 0,
                max_pops: if light_uses_terminal_net { 48 } else { 16 },
            }
        } else {
            Budget {
                evals: 0,
                max_evals: 48,
                pops: 0,
                max_pops: 48,
            }
        };
        let mut heavy =
            compose_run(store, graph, from, to, vc, mode, true, &mut heavy_budget, false, fallback, leg_caches, compare_dist);
        // 予算超過で打ち切られた heavy 探索は不完全であり、見つかった
        // 候補が最安とは限らない。担当B（小牧発型: pops 49/48 で
        // 中央道候補に届かなかった）と担当C（鳴門着型: 予算48超過で
        // 瀬戸大橋経由候補に届かなかった）が同じ箇所を別条件で直して
        // いたため統合した: pops/evals どちらかの超過で、予算を
        // max(128, 元予算の4倍) にして再探索し、候補同士を比較して
        // 選ぶ。従来の light/heavy とも無回答の場合の予算128再探索も
        // これに含まれる。
        if heavy_budget.pops > heavy_budget.max_pops
            || heavy_budget.evals > heavy_budget.max_evals
        {
            let retry = compose_run(
                store,
                graph,
                from,
                to,
                vc,
                mode,
                true,
                &mut Budget {
                    evals: 0,
                    max_evals: (heavy_budget.max_evals * 4).max(128),
                    pops: 0,
                    max_pops: (heavy_budget.max_pops * 4).max(128),
                },
                false,
                fallback,
                leg_caches,
                compare_dist,
            );
            heavy = match (heavy, retry) {
                (Some(h), Some(r)) => {
                    if fare_key_select(&r.fares, r.dist) < fare_key_select(&h.fares, h.dist) {
                        Some(r)
                    } else {
                        Some(h)
                    }
                }
                (h, r) => h.or(r),
            };
        }
        // 物理検査: 違反候補は採用せず、もう一方/後段に回す。
        let light = light.filter(|c| physical_ok(graph, &c.path));
        let heavy = heavy.filter(|c| physical_ok(graph, &c.path));
        let result = match (light, heavy) {
            (None, h) => h,
            (l, None) => l,
            (Some(l), Some(h)) => {
                // light/heavy の最終比較。ETC優先時はモードによらず
                // 辞書式キー（ETC→通常→距離）、通常優先時（旧意味論）
                // は探索モードのスロットのみ。heavy は厳密に良い
                // 場合のみ採用し、同点は light を残す（従来順序）。
                let heavy_better = if etc_priority() || normal_pool_fix() {
                    fare_key_select(&h.fares, h.dist) < fare_key_select(&l.fares, l.dist)
                } else {
                    let lc = if mode == ComposeMode::Etc { l.fares.etc } else { l.fares.normal };
                    let hc = if mode == ComposeMode::Etc { h.fares.etc } else { h.fares.normal };
                    hc.is_some() && (lc.is_none() || hc.unwrap() < lc.unwrap())
                };
                if heavy_better {
                    Some(h)
                } else {
                    Some(l)
                }
            }
        };
        if result.is_some() {
            return result;
        }
        if !allow_multi {
            return None;
        }
        let mut multi_budget = Budget {
            evals: 0,
            max_evals: if union_budget { 160 } else { 128 },
            pops: 0,
            max_pops: if union_budget { 160 } else { 128 },
        };
        let multi =
            compose_run(store, graph, from, to, vc, mode, true, &mut multi_budget, true, fallback, leg_caches, compare_dist)
                .filter(|c| physical_ok(graph, &c.path));
        if multi.is_some() {
            return multi;
        }
        // FIX69: 予算上限で打ち切られて失敗した場合に限り、予算を
        // 256 に広げて1回だけ再試行する（最終段であり既存回答には
        // 到達しない）。FIX70: この再試行は fallback=true のみ。
        if fallback
            && (multi_budget.pops > multi_budget.max_pops
                || multi_budget.evals > multi_budget.max_evals)
        {
            return compose_run(
                store,
                graph,
                from,
                to,
                vc,
                mode,
                true,
                &mut Budget {
                    evals: 0,
                    max_evals: 256,
                    pops: 0,
                    max_pops: 256,
                },
                true,
                fallback,
                leg_caches,
                compare_dist,
            )
            .filter(|c| physical_ok(graph, &c.path));
        }
        None
    };
    if !etc_priority() && !normal_pool_fix() {
        // 通常優先（旧意味論）: Normal モードを先に試し、成功したら
        // Etc モードは試さない。
        let normal = run_mode(ComposeMode::Normal, &mut leg_caches);
        if normal.is_some() {
            return normal;
        }
        return run_mode(ComposeMode::Etc, &mut leg_caches);
    }
    if crate::flags::flags().leg_union {
        if let Some((leg_dist, leg_normal)) = compare_dist {
            // leg_union + P5比較: 大回り脱出が目的のため、グラフ解
            // より通常料金が安いモード候補の中で最短距離を選ぶ。
            // 通常最安の東回り合成（千葉東→東京193.9km/6,550円）が
            // 公式級のアクアライン合成（133.1km/8,210円）を阻む
            // 問題への対処。該当候補が無ければ従来の通常優先選択に
            // 落ちる（採用条件で弾かれる）。
            let normal_c = run_mode(ComposeMode::Normal, &mut leg_caches);
            trace_stage("compose_mode_normal", normal_c.as_ref().map(|c| &c.fares), normal_c.as_ref().map(|c| c.dist));
            let etc_c = run_mode(ComposeMode::Etc, &mut leg_caches);
            trace_stage("compose_mode_etc", etc_c.as_ref().map(|c| &c.fares), etc_c.as_ref().map(|c| c.dist));
            let mut cands: Vec<CompResult> = Vec::new();
            if let Some(c) = normal_c { cands.push(c); }
            if let Some(c) = etc_c { cands.push(c); }
            // 最短距離の優先は通常料金が最安候補の1.3倍以内の
            // 候補に限る。通常優先の原則下で、距離が僅かに短い
            // 代わりに通常料金が倍増する候補（アクアラインETC
            // モード候補等）を選んではならない（茅ヶ崎西→中野
            // 特大: 通常9,560円/109.3kmに対し19,370円/105.4kmを
            // 選んだ型。千葉東→東京のアクアライン合成8,210円は
            // 最安6,550円の1.26倍で帯内）。
            // ETC専用端点ODでは通常枠が抑制されるため、最短優先
            // ではなくETC最安で選ぶ（通常料金の帯で判定すると、
            // 通常は高いがETCは安いアクアライン候補が帯外になり
            // 湾岸大回りが残る。ETCの帯で最短を選んでも、ETCが
            // 帯内の大回り候補が残る型が出た）。
            if normal_pool_fix() && ETC_ONLY_SELECT.with(|c| c.get()) {
                // 採用条件（通常・距離とも leg より小さい）を満たす
                // 候補の中でETC最安を選ぶ。満たさない候補を選ぶと
                // 採用されず、大回り leg がそのまま残る。
                let mut best: Option<CompResult> = None;
                for c in cands.into_iter().filter(|c| {
                    c.fares.normal.map(|n| n < leg_normal).unwrap_or(false)
                        && c.dist < leg_dist
                }) {
                    let better = match &best {
                        None => true,
                        Some(b) => {
                            fare_key_select(&c.fares, c.dist)
                                < fare_key_select(&b.fares, b.dist)
                        }
                    };
                    if better {
                        best = Some(c);
                    }
                }
                return best;
            }
            let primary = |c: &CompResult| c.fares.normal;
            let leg_primary = leg_normal;
            let cheapest_eligible = cands
                .iter()
                .filter_map(|c| primary(c))
                .filter(|n| *n < leg_primary)
                .fold(f64::INFINITY, f64::min);
            let eligible: Vec<&CompResult> = cands
                .iter()
                .filter(|c| {
                    primary(c)
                        .map(|n| n < leg_primary && n <= cheapest_eligible * 1.3)
                        .unwrap_or(false)
                })
                .collect();
            // 最短優先は、最安候補より距離が1割以上短い場合に限る
            // （千葉東→東京: 193.9km→133.1km。数km短い代わりに
            // 通常料金が上がる候補で通常優先を崩さない）。
            let cheapest_dist = cands
                .iter()
                .filter(|c| primary(c).map(|n| n == cheapest_eligible).unwrap_or(false))
                .map(|c| c.dist)
                .fold(f64::INFINITY, f64::min);
            let best_dist = eligible
                .iter()
                .map(|c| c.dist)
                .fold(f64::INFINITY, f64::min);
            if !eligible.is_empty() && best_dist <= cheapest_dist * 0.9 {
                // 最短候補を所有権ごと取り出す（同距離は通常安い方）。
                let mut best: Option<CompResult> = None;
                for c in cands {
                    if primary(&c)
                        .map(|n| n < leg_primary && n <= cheapest_eligible * 1.3)
                        .unwrap_or(false)
                        && (c.dist - best_dist).abs() < 1e-9
                    {
                        let better = match &best {
                            None => true,
                            Some(b) => primary(&c).unwrap_or(f64::INFINITY)
                                < primary(b).unwrap_or(f64::INFINITY),
                        };
                        if better {
                            best = Some(c);
                        }
                    }
                }
                return best;
            }
            // 該当なし: 通常優先で1つ返す（採用条件で弾かれる）。
            let mut best: Option<CompResult> = None;
            for c in cands {
                let better = match &best {
                    None => true,
                    Some(b) => fare_key_select(&c.fares, c.dist) < fare_key_select(&b.fares, b.dist),
                };
                if better {
                    best = Some(c);
                }
            }
            return best;
        }
    }
    if normal_pool_fix() && !etc_priority() {
        // normal_pool_fix: 両モードの候補を fare_key
        // （通常→ETC→距離、nullはINF）で比較して選ぶ。
        // 探索モードは候補生成の都合であり、最初に成功した
        // モードの候補が最安とは限らない。同点は Normal 側。
        let normal = run_mode(ComposeMode::Normal, &mut leg_caches);
        trace_stage("compose_mode_normal", normal.as_ref().map(|c| &c.fares), normal.as_ref().map(|c| c.dist));
        let etc = run_mode(ComposeMode::Etc, &mut leg_caches);
        trace_stage("compose_mode_etc", etc.as_ref().map(|c| &c.fares), etc.as_ref().map(|c| c.dist));
        return match (normal, etc) {
            (Some(n), Some(e)) => {
                if fare_key_select(&e.fares, e.dist) < fare_key_select(&n.fares, n.dist) {
                    Some(e)
                } else {
                    Some(n)
                }
            }
            (n, e) => n.or(e),
        };
    }
    // ETC優先（2026-12-27 決定）: 両モードで探索し、選択基準
    // （ETC→通常→距離）で比較して採用する。Etc モード単独では
    // 探索予算・剪定の都合で従来（Normal モード）が見つけていた
    // ETC最安候補を取りこぼし、ETC自体が値上がりする例が出た
    // （旧クリーン27件中5件、2026-12-27 実測）。同点は Etc 側を残す。
    let etc = run_mode(ComposeMode::Etc, &mut leg_caches);
    let normal = run_mode(ComposeMode::Normal, &mut leg_caches);
    match (etc, normal) {
        (Some(e), Some(n)) => {
            if fare_key(&n.fares, n.dist) < fare_key(&e.fares, e.dist) {
                Some(n)
            } else {
                Some(e)
            }
        }
        (e, n) => e.or(n),
    }
}

fn sum_nullable(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x + y),
        _ => None,
    }
}

#[derive(Clone)]
struct Rec {
    cost: f64,
    normal: Option<f64>,
    etc: Option<f64>,
    midnight: Option<f64>,
    holiday: Option<f64>,
    dist: f64,
    path: Vec<String>,
    legs: Vec<CompLeg>,
}

fn compose_run(
    store: &Store,
    graph: Option<&Graph>,
    from: &str,
    to: &str,
    vc: VehicleClass,
    mode: ComposeMode,
    allow_graph_legs: bool,
    budget: &mut Budget,
    multi_state: bool,
    fallback: bool,
    leg_caches: &mut LegCaches,
    compare_dist: Option<(f64, f64)>,
) -> Option<CompResult> {
    let fixed = store.meta.fixed.as_ref()?;
    if fixed.portals.as_ref().map(|p| p.is_empty()).unwrap_or(true) && fixed.gateways.is_none() {
        return None;
    }
    let region_of = &store.statics.region_of;

    // FIX41 activePairNets
    let mut active_pair_nets: IndexMap<String, PairNetwork, crate::types::FxBuildHasher> = IndexMap::default();
    if let Some(pair_networks) = &fixed.pair_networks {
        let mut portal_nodes: HashSet<&str> = HashSet::new();
        if let Some(portals) = &fixed.portals {
            for p in portals {
                portal_nodes.insert(&p.a);
                portal_nodes.insert(&p.b);
            }
        }
        for (net, info) in pair_networks {
            if info.nodes.iter().any(|n| portal_nodes.contains(n.as_str())) {
                continue;
            }
            if !info.nodes.iter().any(|n| n == from) && !info.nodes.iter().any(|n| n == to) {
                continue;
            }
            active_pair_nets.insert(net.clone(), info.clone());
        }
    }
    let mut pair_nets_of: IndexMap<String, Vec<String>, crate::types::FxBuildHasher> = IndexMap::default();
    for (net, info) in &active_pair_nets {
        for node in &info.nodes {
            pair_nets_of.entry(node.clone()).or_default().push(net.clone());
        }
    }
    if fixed.pair_networks.is_some() && graph.is_some() {
        for (net, info) in &store.statics.terminal_nets {
            if active_pair_nets.contains_key(net) {
                continue;
            }
            for node in &info.nodes {
                let arr = pair_nets_of.entry(node.clone()).or_default();
                if !arr.contains(&net) {
                    arr.push(net.clone());
                }
            }
        }
    }
    let region_from = region_of.get(from)?.clone();
    let region_to = region_of.get(to)?.clone();
    if compare_dist.is_none() && region_from == region_to && region_from.starts_with("G:") {
        return None;
    }
    if region_from == region_to && region_from.starts_with("P:") {
        let kind_from = store
            .meta
            .node_by_id
            .get(from)
            .map(|&i| store.meta.nodes[i].kind.as_str());
        let kind_to = store
            .meta
            .node_by_id
            .get(to)
            .map(|&i| store.meta.nodes[i].kind.as_str());
        if kind_from == Some("ic") && kind_to == Some("ic") {
            return None;
        }
    }

    let portal_adj = &store.statics.portal_adj;

    // リージョン間距離 BFS
    let region_dist: HashMap<String, i64> = {
        let mut radj: IndexMap<String, IndexSet<String>> = IndexMap::new();
        for (a, peers) in portal_adj {
            let ra = match region_of.get(a) {
                Some(r) => r.clone(),
                None => continue,
            };
            for b in peers {
                let rb = match region_of.get(b) {
                    Some(r) => r.clone(),
                    None => continue,
                };
                if rb == ra {
                    continue;
                }
                radj.entry(ra.clone()).or_default().insert(rb);
            }
        }
        if !active_pair_nets.is_empty() {
            for (net, info) in &active_pair_nets {
                let pr = format!("P:{net}");
                for node in &info.nodes {
                    if let Some(rn) = region_of.get(node) {
                        if rn != &pr {
                            radj.entry(rn.clone()).or_default().insert(pr.clone());
                            radj.entry(pr.clone()).or_default().insert(rn.clone());
                        }
                    }
                }
            }
        }
        let mut dist: HashMap<String, i64> = HashMap::new();
        dist.insert(region_to.clone(), 0);
        let mut queue: Vec<String> = vec![region_to.clone()];
        while !queue.is_empty() {
            let r = queue.remove(0);
            if let Some(neighbors) = radj.get(&r) {
                for s in neighbors {
                    if !dist.contains_key(s) {
                        let d = dist.get(&r).copied().unwrap_or(0) + 1;
                        dist.insert(s.clone(), d);
                        queue.push(s.clone());
                    }
                }
            }
        }
        dist
    };

    let mut vertices: IndexSet<String> = IndexSet::new();
    vertices.insert(from.to_string());
    vertices.insert(to.to_string());
    for k in portal_adj.keys() {
        vertices.insert(k.clone());
    }
    if let Some(g) = graph {
        for info in active_pair_nets.values() {
            for node in &info.nodes {
                if g.adj.contains_key(node) {
                    vertices.insert(node.clone());
                }
            }
        }
    }
    if vertices.len() > 240 {
        return None;
    }
    let mut mates: IndexMap<String, Vec<String>, crate::types::FxBuildHasher> = IndexMap::default();
    for v in &vertices {
        if let Some(r) = region_of.get(v) {
            mates.entry(r.clone()).or_default().push(v.clone());
        }
    }
    let mut pair_mates: IndexMap<String, Vec<String>, crate::types::FxBuildHasher> = IndexMap::default();
    for v in &vertices {
        if let Some(nets) = pair_nets_of.get(v) {
            for net in nets {
                pair_mates.entry(net.clone()).or_default().push(v.clone());
            }
        }
    }

    // leg 評価（メモ化）。budget は呼び出し側と共有。
    struct LegEvaluator<'a> {
        store: &'a Store,
        graph: Option<&'a Graph>,
        vc: VehicleClass,
        allow_graph_legs: bool,
        trip_from: &'a str,
        trip_to: &'a str,
        fallback: bool,
        region_of: &'a IndexMap<String, String, crate::types::FxBuildHasher>,
        pair_nets_of: &'a IndexMap<String, Vec<String>, crate::types::FxBuildHasher>,
        portal_adj: &'a IndexMap<String, Vec<String>, crate::types::FxBuildHasher>,
        /// run 内キャッシュ（予算超過 None はここだけに置く）。
        cache: HashMap<String, Option<CompLeg>, crate::types::FxBuildHasher>,
        /// compose_run 間で共有するキャッシュ（allow_graph_legs 別）。
        shared: &'a mut HashMap<String, SharedLeg, crate::types::FxBuildHasher>,
        /// 直近の leg_between_inner が消費した budget.evals。
        last_eval_cost: i64,
        /// 直近の計算が予算超過で打ち切られたか（共有してはいけない）。
        last_budget_blocked: bool,
        /// P5比較モード（leg_union 時は直接グラフlegを除外し
        /// ポータル合成を強制する。比較対象のグラフ解そのものを
        /// 合成結果として返すのは無意味で、予算も食うため）。
        compare_mode: bool,
    }
    impl<'a> LegEvaluator<'a> {
        fn leg_between(&mut self, u: &str, v: &str, budget: &mut Budget) -> Option<CompLeg> {
            let key = format!("{u}|{v}");
            if let Some(hit) = self.cache.get(&key) {
                return hit.clone();
            }
            if let Some(shared) = self.shared.get(&key) {
                let (result, eval_cost) = (shared.result.clone(), shared.eval_cost);
                if eval_cost > 0 {
                    budget.evals += eval_cost;
                    if budget.evals > budget.max_evals {
                        self.cache.insert(key, None);
                        return None;
                    }
                }
                self.cache.insert(key, result.clone());
                return result;
            }
            self.last_eval_cost = 0;
            self.last_budget_blocked = false;
            let result = self.leg_between_inner(u, v, budget).and_then(|mut leg| {
                // 最初の leg（u=from）と最後の leg（v=to）は端点方向に
                // 反したら使わない。Dijkstra が別ポータル・別 leg
                // 組み合わせの代替合成を選ぶ（次善探索）。
                // 方向判定修正: fallback の有無によらず適用する。
                // 違反候補を返して事後判定で全体を無回答化するのが
                // C4件（中国豊中→土居等）の主因だった。
                leg.entry_sign = leg_entry_sign(self.store, self.graph, u, v, &leg.leg.path);
                leg.exit_sign = leg_exit_sign(self.store, self.graph, u, v, &leg.leg.path);
                let full_path: Vec<String> = if leg.leg.path.first().map(|s| s.as_str()) == Some(u) {
                    leg.leg.path.clone()
                } else {
                    let mut p = vec![u.to_string()];
                    p.extend(leg.leg.path.iter().cloned());
                    p
                };
                if dir_filter_active(self.fallback)
                    && u == self.trip_from
                    && !entry_dir_ok(
                        self.store,
                        self.graph,
                        self.trip_from,
                        &full_path,
                        Some(self.trip_to),
                        Some(self.vc),
                    )
                {
                    return None;
                }
                if dir_filter_active(self.fallback)
                    && v == self.trip_to
                    && !exit_dir_ok(
                        self.store,
                        self.graph,
                        self.trip_to,
                        &full_path,
                        Some(self.trip_from),
                        Some(self.vc),
                    )
                {
                    return None;
                }
                Some(leg)
            });
            if !self.last_budget_blocked {
                self.shared.insert(
                    key.clone(),
                    SharedLeg {
                        result: result.clone(),
                        eval_cost: self.last_eval_cost,
                    },
                );
            }
            self.cache.insert(key, result.clone());
            result
        }
        fn leg_between_inner(&mut self, u: &str, v: &str, budget: &mut Budget) -> Option<CompLeg> {
            let store = self.store;
            let fixed = store.meta.fixed.as_ref().unwrap();
            if self
                .portal_adj
                .get(u)
                .map(|peers| peers.iter().any(|p| p == v))
                .unwrap_or(false)
            {
                return Some(CompLeg {
                    leg: std::rc::Rc::new(LegResult {
                        fares: FareSet {
                            normal: Some(0.0),
                            etc: Some(0.0),
                            midnight: Some(0.0),
                            holiday: Some(0.0),
                        },
                        dist: 0.0,
                        path: vec![v.to_string()],
                        steps: Vec::new(),
                        entry_sign: None,
                        exit_sign: None,
                        rescue: false,
                    }),
                    from: u.to_string(),
                    to: v.to_string(),
                    flat_net: None,
                    pair_net: None,
                    portal: true,
                    entry_sign: None,
                    exit_sign: None,
                });
            }
            let ru = self.region_of.get(u).cloned();
            if ru.is_none() || ru.as_deref() != self.region_of.get(v).map(|s| s.as_str()) {
                let nv = self.pair_nets_of.get(v);
                let mut shared: Option<String> = None;
                if let Some(nv) = nv {
                    for net in self.pair_nets_of.get(u).map(|x| x.as_slice()).unwrap_or(&[]) {
                        if nv.contains(net) {
                            shared = Some(net.clone());
                            break;
                        }
                    }
                }
                let shared = shared?;
                let pair = store.pairs.get(u, v, self.vc)?;
                if pair.n.is_none() && pair.e.is_none() {
                    return None;
                }
                return Some(CompLeg {
                    leg: std::rc::Rc::new(LegResult {
                        fares: FareSet {
                            normal: pair.n,
                            etc: pair.e,
                            midnight: pair.m,
                            holiday: pair.h,
                        },
                        dist: leg_dist_km(store, self.graph, u, v, pair.d),
                        path: vec![u.to_string(), v.to_string()],
                        steps: Vec::new(),
                        entry_sign: None,
                        exit_sign: None,
                        rescue: false,
                    }),
                    from: u.to_string(),
                    to: v.to_string(),
                    flat_net: None,
                    pair_net: Some(shared),
                    portal: false,
                    entry_sign: None,
                    exit_sign: None,
                });
            }
            let ru = ru.unwrap();
            if ru.starts_with("G:") {
                if crate::flags::flags().leg_union
                    && self.compare_mode
                    && u == self.trip_from
                    && v == self.trip_to
                {
                    return None;
                }
                if !self.allow_graph_legs {
                    let leg = kv_only_leg(store, self.graph, u, v, self.vc)?;
                    return Some(CompLeg::new(std::rc::Rc::new(leg), u, v));
                }
                self.last_eval_cost = 1;
                budget.evals += 1;
                if budget.evals > budget.max_evals {
                    self.last_budget_blocked = true;
                    return None;
                }
                let leg = leg_fare(
                    store,
                    self.graph,
                    u,
                    v,
                    self.vc,
                    false,
                    false,
                    self.fallback,
                    EndpointDir {
                        entry_peer: if u == self.trip_from {
                            Some(self.trip_to)
                        } else {
                            None
                        },
                        exit_peer: if v == self.trip_to {
                            Some(self.trip_from)
                        } else {
                            None
                        },
                        etc_only: false,
                    },
                )?;
                return Some(CompLeg::new(leg, u, v));
            }
            if let Some(net) = ru.strip_prefix("F:") {
                let fare = fixed.networks.get(net)?.fares[self.vc.idx()]?;
                return Some(CompLeg {
                    leg: std::rc::Rc::new(LegResult {
                        fares: FareSet {
                            normal: Some(fare),
                            etc: Some(fare),
                            midnight: fixed.networks.get(net)?.fares_midnight[self.vc.idx()],
                            holiday: fixed.networks.get(net)?.fares_holiday[self.vc.idx()],
                        },
                        dist: leg_dist_km(store, self.graph, u, v, None),
                        path: vec![u.to_string(), v.to_string()],
                        steps: Vec::new(),
                        entry_sign: None,
                        exit_sign: None,
                        rescue: false,
                    }),
                    from: u.to_string(),
                    to: v.to_string(),
                    flat_net: Some(net.to_string()),
                    pair_net: None,
                    portal: false,
                    entry_sign: None,
                    exit_sign: None,
                });
            }
            let net = ru[2..].to_string();
            let pair = store.pairs.get(u, v, self.vc)?;
            if pair.n.is_none() && pair.e.is_none() {
                return None;
            }
            Some(CompLeg {
                leg: std::rc::Rc::new(LegResult {
                    fares: FareSet {
                        normal: pair.n,
                        etc: pair.e,
                        midnight: pair.m,
                        holiday: pair.h,
                    },
                    dist: leg_dist_km(store, self.graph, u, v, pair.d),
                    path: vec![u.to_string(), v.to_string()],
                    steps: Vec::new(),
                    entry_sign: None,
                    exit_sign: None,
                rescue: false,
                }),
                from: u.to_string(),
                to: v.to_string(),
                flat_net: None,
                pair_net: Some(net),
                portal: false,
                entry_sign: None,
                exit_sign: None,
            })
        }
    }
    let mut evaluator = LegEvaluator {
        store,
        graph,
        vc,
        allow_graph_legs,
        trip_from: from,
        trip_to: to,
        fallback,
        region_of,
        pair_nets_of: &pair_nets_of,
        portal_adj,
        cache: HashMap::default(),
        shared: if allow_graph_legs {
            &mut leg_caches.graph
        } else {
            &mut leg_caches.kv
        },
        last_eval_cost: 0,
        last_budget_blocked: false,
        compare_mode: compare_dist.is_some(),
    };

    let leg_cost = |leg: &CompLeg| -> Option<f64> {
        if mode == ComposeMode::Etc {
            leg.leg.fares.etc
        } else {
            leg.leg.fares.normal
        }
    };

    // mateList 構築（単一/複数保持で共通）
    let build_mate_list = |unode: &str| -> Vec<String> {
        let mut mate_list: Vec<String> = mates
            .get(region_of.get(unode).map(|s| s.as_str()).unwrap_or(""))
            .cloned()
            .unwrap_or_default();
        for net in pair_nets_of.get(unode).map(|v| v.as_slice()).unwrap_or(&[]) {
            for v in pair_mates.get(net).map(|v| v.as_slice()).unwrap_or(&[]) {
                if !mate_list.contains(v) {
                    mate_list.push(v.clone());
                }
            }
        }
        // P5比較モード: region_dist方式は同一Gで全滅するため、
        // 楕円絞り込み（直線(from,v)+直線(v,to) <= グラフ解×0.98、
        // 小さい順に上限32件）に替える。
        if let Some((gdist, _)) = compare_dist {
            if allow_graph_legs {
                let mut scored: Vec<(f64, String)> = mate_list
                    .into_iter()
                    .filter_map(|v| {
                        if v == to {
                            return Some((0.0, v));
                        }
                        let e = straight_dist_km(store, from, &v)
                            + straight_dist_km(store, &v, to);
                        if e <= gdist * 0.98 {
                            Some((e, v))
                        } else {
                            None
                        }
                    })
                    .collect();
                scored.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
                scored.truncate(if crate::flags::flags().leg_union { 48 } else { 32 });
                return scored.into_iter().map(|(_, v)| v).collect();
            }
            return mate_list;
        }
        // mate 剪定: region_dist の厳密減少のみ許すと、正当候補
            // （同距離リージョンへの横移動）が消える（C4件）。
            // fallback 再試行では同距離まで許す。
            if allow_graph_legs
            && !fallback
            && region_of
                .get(unode)
                .map(|r| r.starts_with("G:"))
                .unwrap_or(false)
        {
            let du = region_dist
                .get(region_of.get(unode).unwrap())
                .copied()
                .unwrap_or(i64::MAX);
            mate_list.retain(|v| {
                if v == to {
                    return true;
                }
                for net in pair_nets_of.get(v).map(|x| x.as_slice()).unwrap_or(&[]) {
                    if region_dist
                        .get(&format!("P:{net}"))
                        .copied()
                        .unwrap_or(i64::MAX)
                        <= du
                    {
                        return true;
                    }
                }
                portal_adj
                    .get(v)
                    .map(|peers| {
                        peers.iter().any(|w| {
                            if let Some(rw) = region_of.get(w) {
                                if region_dist.get(rw).copied().unwrap_or(i64::MAX) <= du {
                                    return true;
                                }
                            }
                            for net in pair_nets_of.get(w).map(|x| x.as_slice()).unwrap_or(&[]) {
                                if region_dist
                                    .get(&format!("P:{net}"))
                                    .copied()
                                    .unwrap_or(i64::MAX)
                                    <= du
                                {
                                    return true;
                                }
                            }
                            false
                        })
                    })
                    .unwrap_or(false)
            });
        }
        mate_list
    };

    if multi_state {
        #[derive(Clone)]
        struct MRec {
            rec: Rec,
            node: String,
            key: String,
            seen: IndexSet<String>,
        }
        let chain_key = |node: &str, leg: Option<&CompLeg>| -> String {
            if let Some(leg) = leg {
                if let Some(net) = &leg.pair_net {
                    return format!("{node}\u{1}{net}\u{1}{}", leg.from);
                }
                if leg.portal {
                    return format!("{node}\u{1}portal\u{1}{}", leg.from);
                }
            }
            node.to_string()
        };
        let from_region = region_of.get(from).cloned();
        let home_net: Option<String> = from_region
            .as_ref()
            .filter(|r| r.starts_with("P:"))
            .map(|r| r[2..].to_string());
        let mut mbest: IndexMap<String, MRec> = IndexMap::new();
        let start_key = chain_key(from, None);
        let mut seen0 = IndexSet::new();
        seen0.insert(from.to_string());
        mbest.insert(
            start_key.clone(),
            MRec {
                rec: Rec {
                    cost: 0.0,
                    normal: Some(0.0),
                    etc: Some(0.0),
                    midnight: Some(0.0),
                    holiday: Some(0.0),
                    dist: 0.0,
                    path: vec![from.to_string()],
                    legs: Vec::new(),
                },
                node: from.to_string(),
                key: start_key,
                seen: seen0,
            },
        );
        let mut mdone: HashSet<String> = HashSet::new();
        loop {
            let mut u: Option<MRec> = None;
            for rec in mbest.values() {
                if !mdone.contains(&rec.key)
                    && (u.is_none() || rec.rec.cost < u.as_ref().unwrap().rec.cost)
                {
                    u = Some(rec.clone());
                }
            }
            let u = match u {
                Some(u) => u,
                None => break,
            };
            let mut bound = f64::INFINITY;
            for rec in mbest.values() {
                if rec.node == to && rec.rec.cost < bound {
                    bound = rec.rec.cost;
                }
            }
            if u.rec.cost >= bound {
                break;
            }
            mdone.insert(u.key.clone());
            if u.node == to {
                break;
            }
            budget.pops += 1;
            if budget.pops > budget.max_pops {
                break;
            }
            let unode = u.node.clone();
            let portal_peers: Vec<String> = portal_adj.get(&unode).cloned().unwrap_or_default();
            let mate_list = build_mate_list(&unode);
            let mut candidates: IndexSet<String> = IndexSet::new();
            for v in portal_peers.iter().chain(mate_list.iter()) {
                candidates.insert(v.clone());
            }
            candidates.shift_remove(&unode);
            for v in candidates {
                let leg = match evaluator.leg_between(&unode, &v, budget) {
                    Some(l) => l,
                    None => continue,
                };
                let last_leg = u.rec.legs.last();
                if leg.pair_net.is_some()
                    && last_leg.map(|l| l.pair_net.as_ref()) == Some(leg.pair_net.as_ref())
                {
                    let last = last_leg.unwrap();
                    let from_dual = region_of.get(&last.from).map(|s| s.as_str())
                        != Some(format!("P:{}", leg.pair_net.as_ref().unwrap()).as_str());
                    if !from_dual {
                        let direct = store.pairs.get(&last.from, &v, vc);
                        if direct.is_none()
                            || (direct.unwrap().n.is_none() && direct.unwrap().e.is_none())
                        {
                            continue;
                        }
                    }
                }
                if let Some(net) = &leg.pair_net {
                    let mut seq: Vec<Option<String>> = vec![home_net.clone()];
                    for l in &u.rec.legs {
                        seq.push(l.pair_net.clone());
                    }
                    seq.push(Some(net.clone()));
                    let mut ri = seq.len() as i64 - 1;
                    while ri >= 0 && seq[ri as usize].as_deref() == Some(net.as_str()) {
                        ri -= 1;
                    }
                    let mut reentry = false;
                    while ri >= 0 {
                        if seq[ri as usize].as_deref() == Some(net.as_str()) {
                            reentry = true;
                            break;
                        }
                        ri -= 1;
                    }
                    if reentry {
                        continue;
                    }
                }
                let lc = match leg_cost(&leg) {
                    Some(c) => c,
                    None => continue,
                };
                let cost = u.rec.cost + lc;
                let key = chain_key(&v, Some(&leg));
                if mdone.contains(&key) {
                    continue;
                }
                if let Some(prev) = mbest.get(&key) {
                    if prev.rec.cost <= cost {
                        continue;
                    }
                }
                let tail: Vec<String> = if leg.leg.path.first().map(|s| s.as_str()) == Some(unode.as_str()) {
                    leg.leg.path[1..].to_vec()
                } else {
                    leg.leg.path.clone()
                };
                if tail.iter().any(|n| u.seen.contains(n)) {
                    continue;
                }
                // 中間折り返し不可の連結は使わない。
                if let Some(prev) = u.rec.legs.last() {
                    if leg_reversal_infeasible(store, prev, &leg) {
                        continue;
                    }
                }
                // 最終 leg では経路全体の方向違反で判定する。
                // 方向判定修正: fallback の有無によらず適用し、
                // 違反遷移を捨てて次善探索を続ける。
                if v == to {
                    let mut full = u.rec.path.clone();
                    full.extend_from_slice(&tail);
                    if dir_filter_active(fallback)
                        && path_direction_violation(store, graph, from, to, &full, fallback, Some(vc))
                            .is_some()
                    {
                        continue;
                    }
                }
                let mut seen = u.seen.clone();
                for n in &tail {
                    seen.insert(n.clone());
                }
                let mut path = u.rec.path.clone();
                path.extend_from_slice(&tail);
                let mut legs = u.rec.legs.clone();
                legs.push(leg.clone());
                mbest.insert(
                    key.clone(),
                    MRec {
                        rec: Rec {
                            cost,
                            normal: sum_nullable(u.rec.normal, leg.leg.fares.normal),
                            etc: sum_nullable(u.rec.etc, leg.leg.fares.etc),
                            midnight: sum_nullable(u.rec.midnight, leg.leg.fares.midnight),
                            holiday: sum_nullable(u.rec.holiday, leg.leg.fares.holiday),
                            dist: u.rec.dist + leg.leg.dist,
                            path,
                            legs,
                        },
                        node: v.clone(),
                        key,
                        seen,
                    },
                );
            }
        }
        let mut mrec: Option<&MRec> = None;
        for rec in mbest.values() {
            if rec.node == to && (mrec.is_none() || rec.rec.cost < mrec.unwrap().rec.cost) {
                mrec = Some(rec);
            }
        }
        let mrec = mrec?;
        if mrec.rec.legs.is_empty() {
            return None;
        }
        return Some(CompResult {
            fares: FareSet {
                normal: mrec.rec.normal,
                etc: mrec.rec.etc,
                midnight: mrec.rec.midnight,
                holiday: mrec.rec.holiday,
            },
            dist: js_round(mrec.rec.dist * 10.0) / 10.0,
            path: mrec.rec.path.clone(),
            legs: mrec.rec.legs.clone(),
        });
    }

    let mut best: IndexMap<String, Rec> = IndexMap::new();
    best.insert(
        from.to_string(),
        Rec {
            cost: 0.0,
            normal: Some(0.0),
            etc: Some(0.0),
            midnight: Some(0.0),
            holiday: Some(0.0),
            dist: 0.0,
            path: vec![from.to_string()],
            legs: Vec::new(),
        },
    );
    let mut done: HashSet<String> = HashSet::new();
    loop {
        let mut u: Option<String> = None;
        let mut u_cost = f64::INFINITY;
        for (node, rec) in &best {
            if !done.contains(node) && rec.cost < u_cost {
                u = Some(node.clone());
                u_cost = rec.cost;
            }
        }
        let u = match u {
            Some(u) => u,
            None => break,
        };
        if let Some(bound) = best.get(to) {
            if u_cost >= bound.cost {
                break;
            }
        }
        done.insert(u.clone());
        if u == to {
            break;
        }
        budget.pops += 1;
        if budget.pops > budget.max_pops {
            break;
        }
        let rec = best.get(&u).unwrap().clone();
        let portal_peers: Vec<String> = portal_adj.get(&u).cloned().unwrap_or_default();
        let mate_list = build_mate_list(&u);
        let mut candidates: IndexSet<String> = IndexSet::new();
        for v in portal_peers.iter().chain(mate_list.iter()) {
            candidates.insert(v.clone());
        }
        candidates.shift_remove(&u);
        for v in candidates {
            if done.contains(&v) {
                continue;
            }
            let leg = match evaluator.leg_between(&u, &v, budget) {
                Some(l) => l,
                None => continue,
            };
            let last_leg = rec.legs.last();
            if leg.pair_net.is_some()
                && last_leg.map(|l| l.pair_net.as_ref()) == Some(leg.pair_net.as_ref())
            {
                let last = last_leg.unwrap();
                let from_dual = region_of.get(&last.from).map(|s| s.as_str())
                    != Some(format!("P:{}", leg.pair_net.as_ref().unwrap()).as_str());
                if !from_dual {
                    let direct = store.pairs.get(&last.from, &v, vc);
                    if direct.is_none()
                        || (direct.unwrap().n.is_none() && direct.unwrap().e.is_none())
                    {
                        continue;
                    }
                }
            }
            let lc = match leg_cost(&leg) {
                Some(c) => c,
                None => continue,
            };
            let cost = rec.cost + lc;
            if let Some(prev) = best.get(&v) {
                if prev.cost <= cost {
                    continue;
                }
            }
            let tail: Vec<String> = if leg.leg.path.first().map(|s| s.as_str()) == Some(u.as_str()) {
                leg.leg.path[1..].to_vec()
            } else {
                leg.leg.path.clone()
            };
            let mut path = rec.path.clone();
            path.extend_from_slice(&tail);
            if let Some(prev) = rec.legs.last() {
                if leg_reversal_infeasible(store, prev, &leg) {
                    continue;
                }
            }
            // 最終 leg では経路全体の方向違反で判定する（次善探索）。
            if v == to
                && dir_filter_active(fallback)
                && path_direction_violation(store, graph, from, to, &path, fallback, Some(vc)).is_some()
            {
                continue;
            }
            let mut legs = rec.legs.clone();
            legs.push(leg.clone());
            best.insert(
                v.clone(),
                Rec {
                    cost,
                    normal: sum_nullable(rec.normal, leg.leg.fares.normal),
                    etc: sum_nullable(rec.etc, leg.leg.fares.etc),
                    midnight: sum_nullable(rec.midnight, leg.leg.fares.midnight),
                    holiday: sum_nullable(rec.holiday, leg.leg.fares.holiday),
                    dist: rec.dist + leg.leg.dist,
                    path,
                    legs,
                },
            );
        }
    }
    let rec = best.get(to)?;
    if rec.legs.is_empty() {
        return None;
    }
    Some(CompResult {
        fares: FareSet {
            normal: rec.normal,
            etc: rec.etc,
            midnight: rec.midnight,
            holiday: rec.holiday,
        },
        dist: js_round(rec.dist * 10.0) / 10.0,
        path: rec.path.clone(),
        legs: rec.legs.clone(),
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ChainKind {
    Kv,
    Portal,
    Flat,
    Graph,
}

impl ChainKind {
    fn name(self) -> &'static str {
        match self {
            ChainKind::Kv => "kv",
            ChainKind::Portal => "portal",
            ChainKind::Flat => "flat",
            ChainKind::Graph => "graph",
        }
    }
}

fn compose_kv_chain(
    store: &Store,
    graph: Option<&Graph>,
    from: &str,
    to: &str,
    vc: VehicleClass,
    fallback: bool,
    // banned 再試行を許すか。最終段（全段無回答時の救済）でのみ
    // true。通常段では初回チェーンのみで、既存回答を置き換えない。
    allow_retry: bool,
    // 構造規則Aの適用範囲（救済段では fallback=false でも true）。
    revisit_scope: bool,
) -> Option<CompResult> {
    let fixed = store.meta.fixed.as_ref();
    if graph.is_none() && fixed.is_none() {
        return None;
    }
    let region_of = &store.statics.region_of;
    let region_from = region_of.get(from).cloned();
    let region_to = region_of.get(to).cloned();
    if let (Some(rf), Some(rt)) = (&region_from, &region_to) {
        if rf == rt && rf.starts_with("P:") {
            let kind_from = store
                .meta
                .node_by_id
                .get(from)
                .map(|&i| store.meta.nodes[i].kind.as_str());
            let kind_to = store
                .meta
                .node_by_id
                .get(to)
                .map(|&i| store.meta.nodes[i].kind.as_str());
            if kind_from == Some("ic") && kind_to == Some("ic") {
                return None;
            }
        }
    }

    // ペアネット多重所属
    let mut pair_nets_of: IndexMap<String, Vec<String>, crate::types::FxBuildHasher> = IndexMap::default();
    let mut included_nets: Vec<String> = Vec::new();
    if let Some(fixed) = fixed {
        if let Some(pair_networks) = &fixed.pair_networks {
            let mut portal_nodes: HashSet<&str> = HashSet::new();
            if let Some(portals) = &fixed.portals {
                for p in portals {
                    portal_nodes.insert(&p.a);
                    portal_nodes.insert(&p.b);
                }
            }
            let add_membership = |pair_nets_of: &mut IndexMap<String, Vec<String>, crate::types::FxBuildHasher>,
                                      net: &str,
                                      nodes: &[String]| {
                for node in nodes {
                    let arr = pair_nets_of.entry(node.clone()).or_default();
                    if !arr.iter().any(|n| n == net) {
                        arr.push(net.to_string());
                    }
                }
            };
            for (net, info) in pair_networks {
                if info.nodes.iter().any(|n| portal_nodes.contains(n.as_str())) {
                    continue;
                }
                if !info.nodes.iter().any(|n| n == from) && !info.nodes.iter().any(|n| n == to) {
                    continue;
                }
                included_nets.push(net.clone());
                add_membership(&mut pair_nets_of, net, &info.nodes);
            }
            if graph.is_some() {
                for (net, info) in &store.statics.terminal_nets {
                    add_membership(&mut pair_nets_of, net, &info.nodes);
                }
            }
        }
    }
    let shared_pair_net = |u: &str, v: &str| -> Option<String> {
        let nv = pair_nets_of.get(v)?;
        for net in pair_nets_of.get(u).map(|x| x.as_slice()).unwrap_or(&[]) {
            if nv.contains(net) {
                return Some(net.clone());
            }
        }
        None
    };

    let portal_adj = &store.statics.portal_adj;
    let flat_members = &store.statics.flat_members;

    let pair_net_of_kv = |a: &str, b: &str| -> Option<String> {
        let ra = region_of.get(a);
        if ra.is_some() && ra == region_of.get(b) {
            let ra = ra.unwrap();
            return if ra.starts_with("P:") {
                Some(ra[2..].to_string())
            } else {
                None
            };
        }
        shared_pair_net(a, b)
    };

    // runModeImpl はクロージャで書くと借用が複雑なため、内部関数として展開する。
    // ETC優先時: 両モードで探索し（モード内は bPrimeAware
    // false→true の従来順で最初の成功をそのモードの候補とする）、
    // 選択基準（ETC→通常→距離）で比較して採用する。compose と
    // 同じく、単独モードでは探索の都合でETC最安候補を取りこぼす
    // ため。同点は Etc モード側を残す。
    // 通常優先時（旧意味論）: Normal→Etc の順で試し、最初の
    // 成功をそのまま返す（両モード比較をしない）。
    // 通常段・banned再試行・最終段救済はいずれもこの関数を通る。
    let modes = if etc_priority() {
        [ComposeMode::Etc, ComposeMode::Normal]
    } else {
        [ComposeMode::Normal, ComposeMode::Etc]
    };
    let mut best: Option<CompResult> = None;
    for mode in modes {
        for b_prime_aware in [false, true] {
            if let Some(result) = kv_chain_run(
                store,
                graph,
                from,
                to,
                vc,
                mode,
                b_prime_aware,
                fallback,
                allow_retry,
                revisit_scope,
                region_of,
                portal_adj,
                flat_members,
                &pair_net_of_kv,
                &included_nets.join("\u{1}"),
            ) {
                trace_stage(
                    &format!(
                        "kv_chain allow_retry={allow_retry} mode={} b_prime={b_prime_aware}",
                        if mode == ComposeMode::Normal { "normal" } else { "etc" }
                    ),
                    Some(&result.fares),
                    Some(result.dist),
                );
                if !etc_priority() && !normal_pool_fix() {
                    return Some(result);
                }
                // normal_pool_fix: モード×b' の全候補を比較する
                // （b' で打ち切らない）。etc_priority 時は従来どおり
                // モード内最初の成功で打ち切る。
                let better = match &best {
                    None => true,
                    Some(b) => fare_key_select(&result.fares, result.dist) < fare_key_select(&b.fares, b.dist),
                };
                if better {
                    best = Some(result);
                }
                if !normal_pool_fix() {
                    break;
                }
            }
        }
    }
    best
}

#[allow(clippy::too_many_arguments)]
fn kv_chain_run(
    store: &Store,
    graph: Option<&Graph>,
    from: &str,
    to: &str,
    vc: VehicleClass,
    mode: ComposeMode,
    b_prime_aware: bool,
    fallback: bool,
    allow_retry: bool,
    revisit_scope: bool,
    region_of: &IndexMap<String, String, crate::types::FxBuildHasher>,
    portal_adj: &IndexMap<String, Vec<String>, crate::types::FxBuildHasher>,
    flat_members: &IndexMap<String, Vec<String>, crate::types::FxBuildHasher>,
    pair_net_of_kv: &dyn Fn(&str, &str) -> Option<String>,
    extra_key: &str,
) -> Option<CompResult> {
    // 探索木は (from, vc, mode, b_prime, pair_nets_of の構成) のみで決まる。
    // TS は宛先ごとに探索し直すが、宛先が最初に pop される時点の prev 木は
    // 全探索の prev 木と一致する（pop 済み状態の dist/prev は後から改善しない）。
    // 中断条件（MAX_POPS/MAX_RELAX）も宛先非依存に再現する。答え不変の共有。
    let tree = kv_tree_cached(
        store,
        graph,
        from,
        vc,
        mode,
        b_prime_aware,
        fallback,
        // FIX70: 入口 peer は本来の OD 相手 to。
        Some(to),
        region_of,
        portal_adj,
        flat_members,
        pair_net_of_kv,
        extra_key,
    );
    let final_key = *tree.first_pop.get(&kv_intern_node(to))?;
    let (result, ban_edge) = kv_price_path(
        store,
        graph,
        from,
        to,
        vc,
        mode,
        fallback,
        fallback || revisit_scope,
        region_of,
        pair_net_of_kv,
        &tree,
        final_key,
    );
    // candidate_pool_fix: 救済段（allow_retry）では最初に通った
    // 候補で終了せず、再試行で得た採用候補を集めて最安を選ぶ。
    // 弱スキャン連続限定で従来は方向違反として落ちていた迂回候補が
    // 通るようになると、合法接近の安い候補（例: 貝塚JCT経由）に
    // 到達する前に高額候補で再試行が打ち切られ値上げになるため。
    // 採用候補の最終 leg 開始遷移を禁止して次善候補を探す。
    let pool_fix = crate::flags::flags().candidate_pool_fix && allow_retry;
    let mut best_rescue: Option<CompResult> = None;
    if result.is_some() {
        if !(pool_fix && crate::flags::flags().rescue_compare) {
            // 初期候補（Dijkstra最安proxy経路）がそのまま通る場合は
            // 順序の問題がないため従来どおり即採用する。収集は
            // 却下を経て再試行で通った候補に対してのみ行う。
            return result;
        }
        // rescue_compare: 初期候補が通っても即採用せず、最終 leg
        // 開始遷移を禁止して次善候補を集める（相異なる採用候補6件・総再試行12回）。
        // 通常段回答より安い救済候補は、初期候補の次善として
        // 現れる型（いよ小松発群等）があるため。初期候補自体も
        // 収集対象に含め、最安を選ぶ。最初 leg の禁止も試したが、
        // FKF着型で合法接近候補への到達を妨げ悪化したため入れない。
        best_rescue = result;
    }
    // banned 再試行は最終段のみ（2026-12-27 方針）。通常段で
    // 再試行候補が後段 composition(true) の既存回答を比較なしに
    // 押しのけ、値上げ2,860件・null化10,272件・物理違反3,169件を
    // 生んだ（72e 全OD実測）ため、全段で無回答だった場合の救済
    // としてだけ使う。部分区間（合成 leg 等）では使わない。
    if !allow_retry {
        return best_rescue;
    }
    // FIX69: 圧縮段（ガードB'・leg 価格付け・端点方向・物理検査）で
    // 落ちた場合は、落ちた遷移を禁止して次善経路で再試行する
    // （相異なる採用候補6件・総再試行12回）。再試行の探索は宛先依存
    // （出口方向フィルタ）のためキャッシュ木を使わず都度探索する。
    // 枠を使い切ったら救済なしとして無回答に倒す（違反経路では答えない）。
    let mut banned: HashSet<String> = HashSet::new();
    let mut ban_edge = ban_edge;
    // 候補収集の枠は「相異なる採用候補6件」で数える。却下・重複の
    // 再試行は枠を消費しない（北九州着型: 却下6回で枠を使い切り、
    // 7回目の旧候補に届かなかった）。総再試行は12回で打ち切る。
    let mut distinct_accepted = if best_rescue.is_some() { 1usize } else { 0usize };
    let mut seen_sigs: HashSet<(Option<i64>, Option<i64>, i64)> = HashSet::new();
    if let Some(r) = &best_rescue {
        seen_sigs.insert((r.fares.normal.map(|v| v as i64), r.fares.etc.map(|v| v as i64), (r.dist * 10.0) as i64));
    }
    for _iter in 0..12 {
        if pool_fix && distinct_accepted >= 6 {
            break;
        }
        let edge = match ban_edge {
            Some(e) if !banned.contains(&e) => e,
            _ => break,
        };
        banned.insert(edge);
        let tree = kv_explore(
            store,
            graph,
            from,
            Some(to),
            vc,
            mode,
            b_prime_aware,
            fallback,
            Some(to),
            region_of,
            portal_adj,
            flat_members,
            pair_net_of_kv,
            extra_key,
            &banned,
        );
        let final_key = match tree.first_pop.get(&kv_intern_node(to)) {
            Some(&k) => k,
            None => break,
        };
        // banned 再試行候補には構造規則Aを常時適用する。
        let (result, next_ban) = kv_price_path(
            store,
            graph,
            from,
            to,
            vc,
            mode,
            fallback,
            true,
            region_of,
            pair_net_of_kv,
            &tree,
            final_key,
        );
        if result.is_some() {
            if !pool_fix {
                return result;
            }
            let cand = result.unwrap();
            // 重複候補（同一料金・距離の再表現）は枠を消費しない。
            // その最終leg banは宛先接近を共有する別候補まで潰すため
            // （KINKI-10着型: 重複の kv:KINKI-11>KINKI-10 ban で旧候補が
            // 到達不能になった）、代わりに内部の分割legを全てbanして
            // leg分解の異なる表現（1 leg価格付け等）を強制する。
            let sig = (cand.fares.normal.map(|v| v as i64), cand.fares.etc.map(|v| v as i64), (cand.dist * 10.0) as i64);
            let is_new_sig = seen_sigs.insert(sig);
            if is_new_sig {
                distinct_accepted += 1;
            }
            let better = match &best_rescue {
                None => true,
                Some(b) => fare_key_select(&cand.fares, cand.dist) < fare_key_select(&b.fares, b.dist),
            };
            if !is_new_sig {
                let mut internal_bans: Vec<String> = Vec::new();
                for leg in cand.legs.iter().take(cand.legs.len().saturating_sub(1)) {
                    if leg.leg.path.len() == 2 && !leg.portal && leg.flat_net.is_none() {
                        let b = format!("kv:{}>{}", leg.from, leg.to);
                        if !banned.contains(&b) {
                            internal_bans.push(b);
                        }
                    }
                }
                if !internal_bans.is_empty() {
                    if better {
                        best_rescue = Some(cand);
                    }
                    ban_edge = Some(internal_bans[0].clone());
                    for b in internal_bans.into_iter().skip(1) {
                        banned.insert(b);
                    }
                    continue;
                }
            }
            if better {
                best_rescue = Some(cand);
            }
        }
        ban_edge = next_ban;
    }
    best_rescue
}

// ===== kv 探索の高速化（等価性保存、2026-12-30） =====
//
// 背景: candidate_pool_fix × normal_pool_fix × rescue_compare の
// 相互作用で、救済段が「通常回答があっても 4 組（モード×b'）全て
// 実行し、各組で初期候補が通っても最終 leg 遷移を ban して最大
// 6 回の banned 再探索で候補収集する」形になり、banned 再探索
// （キャッシュ木を使わない都度 Dijkstra）が支配的になった
// （STN-062 宛先0..8: kv_chain 99%、kv_relax 1.13億回）。
//
// ここでの最適化は探索の意味論を一切変えない:
//   - 緩和の適用順（ポータル→定額→グラフ→KV、各隣接リスト内順序）
//   - pops / relaxations のカウントと MAX_POPS / MAX_RELAX の
//     打ち切り位置（上限が答えに効くため、カウント自体が意味論）
//   - 改善判定（nd < dist - 1e-9）、heap の push/pop 順序と
//     同点処理（tie_rescue 時のノード・状態文字列比較含む）
//   - entry 生成順（eid）、first_pop、prev の付け方
// を全て従来と同一に保ち、1 緩和あたりの文字列処理
// （banned の format! 照合、チェーン状態文字列の生成・intern、
// pair_net 引き、方向判定の再計算）と探索終了時の文字列
// マップ再構築だけを消す。隣接は決定的関数の結果を
// スレッドローカルにキャッシュし（キーに statics/graph/ctx を
// 含め、別データ・別 pair_net 文脈と混線しない）、状態遷移は
// 状態分解形と effective 表で直接計算する。
// 料金上限による枝刈りは入れない: proxy 距離は実料金の下界では
// ない（逓減・税・定額・公表ペア料金で実料金が proxy を下回る）
// ため、現行候補や通常段回答を上回れないことの証明ができない。
use std::cell::RefCell;
use std::rc::Rc;

thread_local! {
    /// ノードID文字列の intern（id は文字列の同一性だけを表し、
    /// 採番順は答えに影響しない。隣接キャッシュが id を保持する
    /// ためリセットしない。 distinct 数はデータのノード数程度）。
    static KV_NODE_INTERN: RefCell<(Vec<Rc<str>>, HashMap<String, u32, FxBuildHasher>)> =
        RefCell::new((Vec::new(), HashMap::default()));
    /// チェーン状態文字列の intern。id 0 は常に ""。
    /// 探索中はリセットせず、探索開始時に上限超過なら分解形・
    /// 構築キャッシュと共に作り直す（キャッシュ木の entry.state は
    /// 探索後に参照されないため、作り直しは答えに影響しない）。
    static KV_STATE_INTERN: RefCell<(Vec<Rc<str>>, HashMap<String, u32, FxBuildHasher>)> =
        RefCell::new((vec![Rc::from("")], HashMap::default()));
    /// pair_net 文脈（included_nets の構成）の intern。
    /// pair_net_of_kv は (statics, graph 有無, included_nets 構成)
    /// で決まるため、この id で隣接・遷移キャッシュを分ける。
    static KV_CTX_INTERN: RefCell<HashMap<(u64, Option<u64>, String), u32, FxBuildHasher>> =
        RefCell::new(HashMap::default());
    static KV_PORTAL_ADJ: RefCell<HashMap<(u64, u32), Rc<[u32]>, FxBuildHasher>> =
        RefCell::new(HashMap::default());
    static KV_FLAT_ADJ: RefCell<HashMap<(u64, u32, u8), Option<(f64, Rc<[u32]>)>, FxBuildHasher>> =
        RefCell::new(HashMap::default());
    static KV_GRAPH_ADJ: RefCell<HashMap<(u64, u32, u8, bool), Rc<[(u32, f64)]>, FxBuildHasher>> =
        RefCell::new(HashMap::default());
    static KV_KV_ADJ: RefCell<HashMap<(u64, u32, u32, u8, u8), Rc<[KvAdjEntry]>, FxBuildHasher>> =
        RefCell::new(HashMap::default());
    static KV_KV_ADJ_ENTRIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// ネットワーク名の intern（pair_net / 状態内 net / used 集合）。
    static KV_NET_INTERN: RefCell<(Vec<Rc<str>>, HashMap<String, u32, FxBuildHasher>)> =
        RefCell::new((Vec::new(), HashMap::default()));
    /// used_csv（使用済みネット集合）の intern。id 0 は空集合。
    /// 集合の実体（net id 列）も併せて保持する。
    static KV_USED_INTERN: RefCell<(Vec<Rc<str>>, Vec<Rc<[u32]>>, HashMap<String, u32, FxBuildHasher>)> =
        RefCell::new((vec![Rc::from("")], vec![Rc::from([] as [u32; 0])], HashMap::default()));
    /// 状態 id -> (net, start ノード, used) の分解形。
    /// 状態文字列の parse 結果で、遷移の直接計算に使う。
    static KV_STATE_INFO: RefCell<Vec<(Option<u32>, u32, u32)>> =
        RefCell::new(vec![(None, 0, 0)]);
    static KV_USED_INSERT: RefCell<HashMap<(u32, u32), u32, FxBuildHasher>> =
        RefCell::new(HashMap::default());
    static KV_STATE_CONSTRUCT: RefCell<HashMap<(Option<u32>, u32, u32), u32, FxBuildHasher>> =
        RefCell::new(HashMap::default());
    /// 以下は現在の statics 専用スロット（statics が変わったら
    /// 探索開始時に作り直す。単一 Store の事前計算では不変）。
    static KV_FAST_STATICS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// net id -> ノード id 別の effective_node（-1 = None）。
    static KV_EFF_TABLES: RefCell<Vec<Option<Vec<i32>>>> = RefCell::new(Vec::new());
    /// net_node_sets のキー順（fallback net 探索の順序）。
    static KV_NET_ORDER: RefCell<Option<Vec<u32>>> = RefCell::new(None);
    /// (u, v) -> pair_net が無い場合の fallback net。
    static KV_FALLBACK_NET: RefCell<HashMap<(u32, u32), Option<u32>, FxBuildHasher>> =
        RefCell::new(HashMap::default());
    /// (start, ev, vc) -> kv_state_next の直接ペア確認結果。
    static KV_DIRECT_OK: RefCell<HashMap<(u32, u32, u8), bool, FxBuildHasher>> =
        RefCell::new(HashMap::default());
    /// 状態 id -> start の region が P:{net} か（-1 未判定）。
    static KV_START_REGION_P: RefCell<Vec<i8>> = RefCell::new(Vec::new());
    // 診断カウンタ: [portal_iter, flat_iter, graph_iter, kv_iter]
    static KV_DIAG: std::cell::Cell<[u64; 4]> = const { std::cell::Cell::new([0; 4]) };
}

fn kv_intern_node(s: &str) -> u32 {
    KV_NODE_INTERN.with(|c| {
        let (table, map) = &mut *c.borrow_mut();
        if let Some(&id) = map.get(s) {
            return id;
        }
        let id = table.len() as u32;
        table.push(Rc::from(s));
        map.insert(s.to_string(), id);
        id
    })
}

fn kv_node_str(id: u32) -> Rc<str> {
    KV_NODE_INTERN.with(|c| c.borrow().0[id as usize].clone())
}

fn kv_intern_state(s: &str) -> u32 {
    if s.is_empty() {
        return 0;
    }
    let id = KV_STATE_INTERN.with(|c| {
        let (table, map) = &mut *c.borrow_mut();
        if let Some(&id) = map.get(s) {
            return id;
        }
        let id = table.len() as u32;
        table.push(Rc::from(s));
        map.insert(s.to_string(), id);
        id
    });
    // 分解形を記録する（状態文字列は format_state_b の正規形のみ）。
    let known = KV_STATE_INFO.with(|c| (id as usize) < c.borrow().len());
    if !known {
        let parsed = parse_state_b(s);
        let info = (
            parsed.net.map(kv_intern_net),
            kv_intern_node(parsed.start),
            kv_intern_used(parsed.used_csv),
        );
        KV_STATE_INFO.with(|c| {
            let mut infos = c.borrow_mut();
            debug_assert_eq!(infos.len(), id as usize);
            infos.push(info);
        });
    }
    id
}

fn kv_intern_net(s: &str) -> u32 {
    KV_NET_INTERN.with(|c| {
        let (table, map) = &mut *c.borrow_mut();
        if let Some(&id) = map.get(s) {
            return id;
        }
        let id = table.len() as u32;
        table.push(Rc::from(s));
        map.insert(s.to_string(), id);
        id
    })
}

fn kv_net_str(id: u32) -> Rc<str> {
    KV_NET_INTERN.with(|c| c.borrow().0[id as usize].clone())
}

fn kv_intern_used(csv: &str) -> u32 {
    if csv.is_empty() {
        return 0;
    }
    KV_USED_INTERN.with(|c| {
        let (table, sets, map) = &mut *c.borrow_mut();
        if let Some(&id) = map.get(csv) {
            return id;
        }
        let id = table.len() as u32;
        table.push(Rc::from(csv));
        sets.push(csv.split(',').map(kv_intern_net).collect());
        map.insert(csv.to_string(), id);
        id
    })
}

fn kv_used_str(id: u32) -> Rc<str> {
    KV_USED_INTERN.with(|c| c.borrow().0[id as usize].clone())
}

fn kv_used_contains(used: u32, net: u32) -> bool {
    KV_USED_INTERN.with(|c| c.borrow().1[used as usize].contains(&net))
}

/// used_insert_csv の id 版（決定的関数のキャッシュ）。
fn kv_used_insert(used: u32, net: u32) -> u32 {
    if kv_used_contains(used, net) {
        return used;
    }
    if let Some(hit) = KV_USED_INSERT.with(|c| c.borrow().get(&(used, net)).copied()) {
        return hit;
    }
    let csv = used_insert_csv(&kv_used_str(used), &kv_net_str(net));
    let id = kv_intern_used(&csv);
    KV_USED_INSERT.with(|c| {
        c.borrow_mut().insert((used, net), id);
    });
    id
}

/// (net, start, used) から状態 id を作る。net=None の場合は
/// format_state_b と同様に start を無視する（正規化）。
fn kv_construct_state(net: Option<u32>, start: u32, used: u32) -> u32 {
    let key = (net, if net.is_some() { start } else { 0 }, used);
    if let Some(hit) = KV_STATE_CONSTRUCT.with(|c| c.borrow().get(&key).copied()) {
        return hit;
    }
    let text = format_state_b(
        net.map(|n| kv_net_str(n)).as_deref(),
        &kv_node_str(key.1),
        &kv_used_str(used),
    );
    let id = kv_intern_state(&text);
    KV_STATE_CONSTRUCT.with(|c| {
        c.borrow_mut().insert(key, id);
    });
    id
}

fn kv_state_info(id: u32) -> (Option<u32>, u32, u32) {
    KV_STATE_INFO.with(|c| c.borrow()[id as usize])
}

/// effective_node(node, net) の表引き版。現在の statics スロット
/// 専用で、表は net ごとに遅延構築し、ノード intern の増加に
/// 合わせて末尾を伸ばす。
fn kv_eff(store: &Store, node: u32, net: u32) -> Option<u32> {
    KV_EFF_TABLES.with(|c| {
        let mut tables = c.borrow_mut();
        if tables.len() <= net as usize {
            tables.resize_with(net as usize + 1, || None);
        }
        if tables[net as usize].is_none() {
            tables[net as usize] = Some(Vec::new());
        }
        let table = tables[net as usize].as_mut().unwrap();
        if (node as usize) >= table.len() {
            let net_str = kv_net_str(net);
            for id in table.len() as u32..=node {
                let eff = store
                    .statics
                    .effective_node(&kv_node_str(id), &net_str)
                    .map(|s| kv_intern_node(&s) as i32)
                    .unwrap_or(-1);
                table.push(eff);
            }
        }
        let v = table[node as usize];
        if v >= 0 {
            Some(v as u32)
        } else {
            None
        }
    })
}

/// pair_net が無い KV 辺の fallback net（kv_state_next の
/// net_node_sets 走査と同一順序・同一条件）の事前計算。
fn kv_fallback_net(store: &Store, u: u32, v: u32) -> Option<u32> {
    if let Some(hit) = KV_FALLBACK_NET.with(|c| c.borrow().get(&(u, v)).copied()) {
        return hit;
    }
    let order: Vec<u32> = KV_NET_ORDER.with(|c| {
        let mut slot = c.borrow_mut();
        if slot.is_none() {
            *slot = Some(
                store
                    .statics
                    .net_node_sets
                    .keys()
                    .map(|k| kv_intern_net(k))
                    .collect(),
            );
        }
        slot.clone().unwrap()
    });
    let mut result = None;
    for net in order {
        if kv_eff(store, u, net).is_some() && kv_eff(store, v, net).is_some() {
            result = Some(net);
            break;
        }
    }
    KV_FALLBACK_NET.with(|c| {
        c.borrow_mut().insert((u, v), result);
    });
    result
}

/// kv_state_next の直接ペア確認（start -> ev の公表ペアが
/// mirror でなく料金を持つか）のキャッシュ版。判定自体は
/// 従来の outs 線形探索と同一。
fn kv_direct_entry_ok(store: &Store, start: u32, ev: u32, vc: VehicleClass) -> bool {
    let key = (start, ev, vc as u8);
    if let Some(hit) = KV_DIRECT_OK.with(|c| c.borrow().get(&key).copied()) {
        return hit;
    }
    let start_str = kv_node_str(start);
    let ev_str = kv_node_str(ev);
    let entry = store
        .pairs
        .outs_of(&start_str)
        .and_then(|outs| outs.iter().find(|(to, _)| to == &*ev_str))
        .and_then(|(_, classes)| classes[vc.idx()]);
    let ok = matches!(entry, Some(e) if !e.mirror && (e.n.is_some() || e.e.is_some()));
    KV_DIRECT_OK.with(|c| {
        c.borrow_mut().insert(key, ok);
    });
    ok
}

/// 状態の start の region が P:{net} か（kv_state_next の
/// 直接ペア確認の発動条件）のキャッシュ版。
fn kv_start_region_is_p(
    region_of: &IndexMap<String, String, FxBuildHasher>,
    state: u32,
    start: u32,
    net: u32,
) -> bool {
    let cached = KV_START_REGION_P.with(|c| {
        let table = c.borrow();
        table.get(state as usize).copied().unwrap_or(-1)
    });
    if cached >= 0 {
        return cached == 1;
    }
    let start_str = kv_node_str(start);
    let net_str = kv_net_str(net);
    let is_p = matches!(
        region_of.get(&*start_str),
        Some(r) if r.len() == net_str.len() + 2 && r.starts_with("P:") && &r[2..] == &*net_str
    );
    KV_START_REGION_P.with(|c| {
        let mut table = c.borrow_mut();
        if table.len() <= state as usize {
            table.resize(state as usize + 1, -1);
        }
        table[state as usize] = is_p as i8;
    });
    is_p
}

fn kv_state_str(id: u32) -> Rc<str> {
    KV_STATE_INTERN.with(|c| c.borrow().0[id as usize].clone())
}

fn kv_ctx_id(statics_id: u64, graph_id: Option<u64>, extra_key: &str) -> u32 {
    KV_CTX_INTERN.with(|c| {
        let mut map = c.borrow_mut();
        let key = (statics_id, graph_id, extra_key.to_string());
        if let Some(&id) = map.get(&key) {
            return id;
        }
        let id = map.len() as u32 + 1;
        map.insert(key, id);
        id
    })
}

/// キャッシュ肥大時の作り直し（探索開始時のみ呼ぶ）。
/// いずれも決定的関数の再計算で同一結果になるため答え不変。
fn kv_reset_caches_if_large(statics_id: u64) {
    if KV_FAST_STATICS.with(|c| c.get()) != statics_id {
        // 別データの探索。statics 依存の表を作り直す。
        KV_FAST_STATICS.with(|c| c.set(statics_id));
        KV_EFF_TABLES.with(|c| c.borrow_mut().clear());
        KV_NET_ORDER.with(|c| *c.borrow_mut() = None);
        KV_FALLBACK_NET.with(|c| c.borrow_mut().clear());
        KV_DIRECT_OK.with(|c| c.borrow_mut().clear());
        KV_START_REGION_P.with(|c| c.borrow_mut().clear());
    }
    let state_len = KV_STATE_INTERN.with(|c| c.borrow().0.len());
    if state_len > 1_000_000 {
        KV_STATE_INTERN.with(|c| {
            let (table, map) = &mut *c.borrow_mut();
            table.clear();
            table.push(Rc::from(""));
            map.clear();
        });
        KV_STATE_INFO.with(|c| {
            let mut infos = c.borrow_mut();
            infos.clear();
            infos.push((None, 0, 0));
        });
        KV_STATE_CONSTRUCT.with(|c| c.borrow_mut().clear());
        KV_START_REGION_P.with(|c| c.borrow_mut().clear());
    }
    if KV_KV_ADJ_ENTRIES.with(|c| c.get()) > 8_000_000 {
        KV_KV_ADJ.with(|c| c.borrow_mut().clear());
        KV_KV_ADJ_ENTRIES.with(|c| c.set(0));
    }
}

fn kv_cache_stats() -> String {
    format!(
        "kv_cache: nodes={} states={} ctx={} portal_adj={} flat_adj={} graph_adj={} kv_adj={}({} entries) nets={} used={} eff_tables={} fallback={} direct_ok={}",
        KV_NODE_INTERN.with(|c| c.borrow().0.len()),
        KV_STATE_INTERN.with(|c| c.borrow().0.len()),
        KV_CTX_INTERN.with(|c| c.borrow().len()),
        KV_PORTAL_ADJ.with(|c| c.borrow().len()),
        KV_FLAT_ADJ.with(|c| c.borrow().len()),
        KV_GRAPH_ADJ.with(|c| c.borrow().len()),
        KV_KV_ADJ.with(|c| c.borrow().len()),
        KV_KV_ADJ_ENTRIES.with(|c| c.get()),
        KV_NET_INTERN.with(|c| c.borrow().0.len()),
        KV_USED_INTERN.with(|c| c.borrow().0.len()),
        KV_EFF_TABLES.with(|c| c.borrow().iter().filter(|t| t.is_some()).count()),
        KV_FALLBACK_NET.with(|c| c.borrow().len()),
        KV_DIRECT_OK.with(|c| c.borrow().len()),
    ) + &format!(" diag={:?}", KV_DIAG.with(|c| c.get()))
}

struct KvAdjEntry {
    v: u32,
    w: f64,
    /// kv_state_next が使うネット: pair_net_of_kv(u, v) があれば
    /// それ、無ければ fallback net 探索の結果。どちらも
    /// (ctx, u, v) で決まるため隣接構築時に確定させる。
    kv_net: Option<u32>,
}

fn kv_portal_adj(
    statics_id: u64,
    u_id: u32,
    u: &str,
    portal_adj: &IndexMap<String, Vec<String>, FxBuildHasher>,
) -> Rc<[u32]> {
    let key = (statics_id, u_id);
    if let Some(hit) = KV_PORTAL_ADJ.with(|c| c.borrow().get(&key).cloned()) {
        return hit;
    }
    let adj: Rc<[u32]> = match portal_adj.get(u) {
        Some(peers) => peers.iter().map(|v| kv_intern_node(v)).collect(),
        None => Rc::from([] as [u32; 0]),
    };
    KV_PORTAL_ADJ.with(|c| {
        c.borrow_mut().insert(key, adj.clone());
    });
    adj
}

fn kv_flat_adj(
    store: &Store,
    statics_id: u64,
    u_id: u32,
    u: &str,
    vc: VehicleClass,
    flat_members: &IndexMap<String, Vec<String>, FxBuildHasher>,
) -> Option<(f64, Rc<[u32]>)> {
    let key = (statics_id, u_id, vc as u8);
    if let Some(hit) = KV_FLAT_ADJ.with(|c| c.borrow().get(&key).cloned()) {
        return hit;
    }
    // 従来の条件分岐と同一: fixed があり、u の定額ネットと
    // その料金（車種別）とメンバー列が全て揃う場合のみ緩和する。
    let adj = (|| {
        let fixed = store.meta.fixed.as_ref()?;
        let net_u = fixed.node_network.get(u)?;
        let fare = fixed.networks.get(net_u).and_then(|n| n.fares[vc.idx()])?;
        let members = flat_members.get(net_u)?;
        let ids: Rc<[u32]> = members.iter().map(|v| kv_intern_node(v)).collect();
        Some((fare, ids))
    })();
    KV_FLAT_ADJ.with(|c| {
        c.borrow_mut().insert(key, adj.clone());
    });
    adj
}

fn kv_graph_adj(graph: &Graph, u_id: u32, u: &str, vc: VehicleClass) -> Rc<[(u32, f64)]> {
    // proxy 重みは etc_priority フラグで変わるためキーに含める。
    let key = (graph.graph_id(), u_id, vc as u8, etc_priority());
    if let Some(hit) = KV_GRAPH_ADJ.with(|c| c.borrow().get(&key).cloned()) {
        return hit;
    }
    let adj: Rc<[(u32, f64)]> = match graph.adj.get(u) {
        Some(entries) => entries
            .iter()
            .map(|e| (kv_intern_node(&e.to), proxy_edge_weight(e, vc)))
            .collect(),
        None => Rc::from([] as [(u32, f64); 0]),
    };
    KV_GRAPH_ADJ.with(|c| {
        c.borrow_mut().insert(key, adj.clone());
    });
    adj
}

#[allow(clippy::too_many_arguments)]
fn kv_kv_adj(
    store: &Store,
    statics_id: u64,
    ctx_id: u32,
    u_id: u32,
    u: &str,
    vc: VehicleClass,
    mode: ComposeMode,
    pair_net_of_kv: &dyn Fn(&str, &str) -> Option<String>,
) -> Rc<[KvAdjEntry]> {
    let key = (statics_id, ctx_id, u_id, vc as u8, mode as u8);
    if let Some(hit) = KV_KV_ADJ.with(|c| c.borrow().get(&key).cloned()) {
        return hit;
    }
    // 従来の KV ループの棄却条件（mirror / 料金なし / モード料金
    // なし）を構築時に適用する。棄却されていた反復は緩和カウント
    // に入らなかったため、事前除去してもカウントは不変。
    let mut entries: Vec<KvAdjEntry> = Vec::new();
    if let Some(outs) = store.pairs.outs_of(u) {
        for (v, classes) in outs {
            let entry = match classes[vc.idx()] {
                Some(e) => e,
                None => continue,
            };
            if entry.mirror || (entry.n.is_none() && entry.e.is_none()) {
                continue;
            }
            let c = if mode == ComposeMode::Etc { entry.e } else { entry.n };
            let c = match c {
                Some(c) => c,
                None => continue,
            };
            let v_id = kv_intern_node(v);
            let kv_net = match pair_net_of_kv(u, v) {
                Some(net) => Some(kv_intern_net(&net)),
                None => kv_fallback_net(store, u_id, v_id),
            };
            entries.push(KvAdjEntry {
                v: v_id,
                w: c,
                kv_net,
            });
        }
    }
    let adj: Rc<[KvAdjEntry]> = entries.into();
    KV_KV_ADJ_ENTRIES.with(|c| c.set(c.get() + adj.len()));
    KV_KV_ADJ.with(|c| {
        c.borrow_mut().insert(key, adj.clone());
    });
    adj
}

/// banned 辺（`${kind}:${u}>${v}`）の事前解析形。
/// wildcard_kv は "kv:*>v"（KV 到達全般の禁止）。
struct BannedEdge {
    kind: ChainKind,
    u: u32,
    v: u32,
    wildcard_kv: bool,
}

/// 解析できない形（u/v に '>' を含む等）が混ざる場合は None を
/// 返し、従来の format! 照合に落とす（答え不変の保険）。
fn parse_banned(banned: &HashSet<String>) -> Option<Vec<BannedEdge>> {
    let mut out = Vec::with_capacity(banned.len());
    for b in banned {
        let (kind_str, rest) = b.split_once(':')?;
        let kind = match kind_str {
            "kv" => ChainKind::Kv,
            "portal" => ChainKind::Portal,
            "flat" => ChainKind::Flat,
            "graph" => ChainKind::Graph,
            _ => return None,
        };
        let (u, v) = rest.split_once('>')?;
        if v.contains('>') {
            return None;
        }
        out.push(BannedEdge {
            kind,
            u: kv_intern_node(u),
            v: kv_intern_node(v),
            wildcard_kv: kind == ChainKind::Kv && u == "*",
        });
    }
    Some(out)
}

/// 現在の pop 元 u に関係する banned（kind, v, 個別一致か, wildcard か）。
fn relevant_banned(edges: &[BannedEdge], u_id: u32) -> Vec<(ChainKind, u32, bool, bool)> {
    edges
        .iter()
        .filter(|e| e.u == u_id || e.wildcard_kv)
        .map(|e| (e.kind, e.v, e.u == u_id, e.wildcard_kv))
        .collect()
}

fn banned_hit(relevant: &[(ChainKind, u32, bool, bool)], kind: ChainKind, v: u32) -> bool {
    relevant.iter().any(|&(ek, ev, specific, wildcard)| {
        ev == v && ((specific && ek == kind) || (wildcard && kind == ChainKind::Kv))
    })
}

struct KvEntry {
    node: u32,
    state: u32,
    dist: f64,
    prev: Option<(u32, ChainKind)>,
}

struct KvTree {
    entries: Vec<KvEntry>,
    /// ノード id -> そのノードが最初に pop された entry id。
    first_pop: HashMap<u32, u32, FxBuildHasher>,
}

#[allow(clippy::too_many_arguments)]
fn kv_tree_cached(
    store: &Store,
    graph: Option<&Graph>,
    from: &str,
    vc: VehicleClass,
    mode: ComposeMode,
    b_prime_aware: bool,
    fallback: bool,
    // FIX70: 入口 peer（本来の OD 相手）。最初の一歩判定にだけ効く。
    entry_peer: Option<&str>,
    region_of: &IndexMap<String, String, crate::types::FxBuildHasher>,
    portal_adj: &IndexMap<String, Vec<String>, crate::types::FxBuildHasher>,
    flat_members: &IndexMap<String, Vec<String>, crate::types::FxBuildHasher>,
    pair_net_of_kv: &dyn Fn(&str, &str) -> Option<String>,
    extra_key: &str,
) -> std::rc::Rc<KvTree> {
    use std::cell::RefCell;
    thread_local! {
        // FIX70: キーに fallback と peer 判定区分を含める。peer が
        // 最初の一歩判定に与える影響は、from 固定のもとでは
        // 「peer 符号で許可が確定 / peer 符号で禁止が確定 /
        // 未確定で経路符号判定」の3区分で完全に決まるため、
        // peer そのものではなく区分をキーに入れる（宛先間で木を
        // 共有できる）。fallback=false では区分は常に 0。
        // graph_id は岩国辺を除いた変種グラフとの混線防止。
        // statics id は別データ（別 Store）との混線防止。
        static KV_CACHE: RefCell<HashMap<(u64, Option<u64>, String, u8, u8, bool, bool, u8, String), std::rc::Rc<KvTree>, FxBuildHasher>> =
            RefCell::new(HashMap::default());
    }
    // 方向判定修正: 最初の一歩判定は fallback の有無によらず
    // 行うため、peer 区分は常にキーに入れる。
    let peer_class: u8 = match entry_peer_decision(store, graph, from, entry_peer) {
        Some(true) => 1,
        Some(false) => 2,
        None => 0,
    };
    let key = (
        store.statics.id,
        graph.map(|g| g.graph_id()),
        from.to_string(),
        vc as u8,
        mode as u8,
        b_prime_aware,
        fallback,
        peer_class,
        extra_key.to_string(),
    );
    if let Some(hit) = KV_CACHE.with(|c| c.borrow().get(&key).cloned()) {
        return hit;
    }
    let tree = std::rc::Rc::new(kv_explore(
        store,
        graph,
        from,
        None,
        vc,
        mode,
        b_prime_aware,
        fallback,
        entry_peer,
        region_of,
        portal_adj,
        flat_members,
        pair_net_of_kv,
        extra_key,
        &HashSet::new(),
    ));
    KV_CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        // 上限到達時は全消去せず半分だけ落とす（作業集合が上限を
        // 超える起点で起点集約が崩れるのを防ぐ。答えは不変）。
        if cache.len() >= 96 {
            let mut n = 0usize;
            cache.retain(|_, _| {
                n += 1;
                n % 2 == 0
            });
        }
        cache.insert(key, tree.clone());
    });
    tree
}

/// kv_explore の作業状態。緩和適用は従来の apply_relax と同一順序・
/// 同一判定で、文字列処理だけを id 照合とキャッシュに置き換える。
struct KvExplore<'a> {
    store: &'a Store,
    graph: Option<&'a Graph>,
    from: &'a str,
    from_id: u32,
    to_id: Option<u32>,
    trip_to: Option<&'a str>,
    vc: VehicleClass,
    b_prime_aware: bool,
    entry_peer: Option<&'a str>,
    region_of: &'a IndexMap<String, String, FxBuildHasher>,
    tie_active: bool,
    // banned（解析形が取れない場合は legacy 文字列照合）
    banned_parsed: Option<Vec<BannedEdge>>,
    banned_legacy: &'a HashSet<String>,
    banned_canon_parsed: Option<Vec<BannedEdge>>,
    banned_canon_legacy: HashSet<String>,
    twin_canon: Option<HashMap<u32, u32, FxBuildHasher>>,
    twin_canon_str: Option<Rc<HashMap<String, String, FxBuildHasher>>>,
    // 最初/最後の一歩判定（端点に方向制限がある場合のみ必要。
    // 無い場合は entry_verdict/exit_verdict が常に Ok を返すため
    // 判定自体を省略できる。判定結果は探索内キャッシュする）
    entry_needed: bool,
    exit_needed: bool,
    entry_cache: HashMap<u32, bool, FxBuildHasher>,
    exit_cache: HashMap<u32, bool, FxBuildHasher>,
    entries: Vec<KvEntry>,
    key_map: HashMap<(u32, u32), u32, FxBuildHasher>,
    heap: Vec<(f64, u32)>,
    relaxations: i64,
    // 現在 pop 中の entry
    cur_k: u32,
    cur_d: f64,
    cur_u: u32,
    cur_state: u32,
    cur_prev_node: Option<u32>,
    relevant: Vec<(ChainKind, u32, bool, bool)>,
    relevant_canon: Vec<(ChainKind, u32, bool, bool)>,
    diag: [u64; 4],
}

impl<'a> KvExplore<'a> {
    fn heap_less(&self, a: &(f64, u32), b: &(f64, u32)) -> bool {
        if a.0 != b.0 {
            return a.0 < b.0;
        }
        if !self.tie_active {
            return false;
        }
        let ea = &self.entries[a.1 as usize];
        let eb = &self.entries[b.1 as usize];
        let na = kv_node_str(ea.node);
        let nb = kv_node_str(eb.node);
        if na != nb {
            return na < nb;
        }
        // b' でない探索では同一ノードの entry は1つしか無いため、
        // ここに来るのは同一 entry 同士（状態文字列も同一）か
        // b' 探索のみ。従来の状態文字列比較と等価。
        let sa = kv_state_str(ea.state);
        let sb = kv_state_str(eb.state);
        if sa != sb {
            return sa < sb;
        }
        a.1 < b.1
    }

    fn heap_push(&mut self, d: f64, v: u32) {
        self.heap.push((d, v));
        let mut i = self.heap.len() - 1;
        while i > 0 {
            let p = (i - 1) >> 1;
            if !self.heap_less(&self.heap[i].clone(), &self.heap[p].clone()) {
                break;
            }
            self.heap.swap(p, i);
            i = p;
        }
    }

    /// b' 状態遷移（hop_state / flat_state / kv_state_next の
    /// 直接計算版。判定・結果は文字列版と同一で、状態分解形と
    /// effective 表で文字列処理を避ける）。None は kv_state_next
    /// の棄却（緩和カウントに入らない）。b' でない場合は状態を
    /// 持たない（従来も状態文字列はキー・判定に使われていなかった）。
    fn transition(&mut self, kind: ChainKind, v: u32, kv_net: Option<u32>) -> Option<u32> {
        if !self.b_prime_aware {
            return Some(0);
        }
        let (net, start, used0) = kv_state_info(self.cur_state);
        match kind {
            // hop_state: 同一ネット内の移動は状態維持、それ以外は
            // ネットを used に移して状態を閉じる。
            ChainKind::Portal | ChainKind::Graph => match net {
                None => Some(self.cur_state),
                Some(net) => {
                    let eu = kv_eff(self.store, self.cur_u, net);
                    let ev = kv_eff(self.store, v, net);
                    if eu.is_some() && eu == ev {
                        Some(self.cur_state)
                    } else {
                        Some(kv_construct_state(None, 0, kv_used_insert(used0, net)))
                    }
                }
            },
            // flat_state: ネットを used に移して状態を閉じる。
            ChainKind::Flat => match net {
                None => Some(self.cur_state),
                Some(net) => Some(kv_construct_state(None, 0, kv_used_insert(used0, net))),
            },
            // kv_state_next: 同一ネット内は状態維持（ただし
            // start が P:net なら直接ペア確認を通らなければ棄却）、
            // ネットを出る場合は used に移し、kv_net へ入る
            // （used 済みネットへの再入は棄却）。
            ChainKind::Kv => {
                let mut used = used0;
                if let Some(net) = net {
                    let eu = kv_eff(self.store, self.cur_u, net);
                    let ev = kv_eff(self.store, v, net);
                    if let (Some(_), Some(ev_id)) = (eu, ev) {
                        if kv_start_region_is_p(self.region_of, self.cur_state, start, net)
                            && !kv_direct_entry_ok(self.store, start, ev_id, self.vc)
                        {
                            None
                        } else {
                            Some(self.cur_state)
                        }
                    } else {
                        used = kv_used_insert(used, net);
                        self.kv_transition_enter(kv_net, used)
                    }
                } else {
                    self.kv_transition_enter(kv_net, used)
                }
            }
        }
    }

    /// kv_state_next の後半: kv_net への進入判定。
    fn kv_transition_enter(&mut self, kv_net: Option<u32>, used: u32) -> Option<u32> {
        let net = match kv_net {
            None => return Some(kv_construct_state(None, 0, used)),
            Some(net) => net,
        };
        if kv_used_contains(used, net) {
            return None;
        }
        match kv_eff(self.store, self.cur_u, net) {
            None => Some(kv_construct_state(None, 0, used)),
            Some(s0) => Some(kv_construct_state(Some(net), s0, used)),
        }
    }

    fn apply(&mut self, v: u32, w: f64, kind: ChainKind, kv_net: Option<u32>) {
        if self.cur_prev_node == Some(v) {
            return;
        }
        // FIX69: 圧縮段で落ちた辺は再試行では使わない。
        match &self.banned_parsed {
            Some(_) => {
                if banned_hit(&self.relevant, kind, v) {
                    return;
                }
                if let Some(canon) = &self.twin_canon {
                    let vc_id = canon.get(&v).copied().unwrap_or(v);
                    if banned_hit(&self.relevant_canon, kind, vc_id) {
                        return;
                    }
                }
            }
            None => {
                // 解析できない banned 形のための従来照合。
                if !self.banned_legacy.is_empty() {
                    let u_str = kv_node_str(self.cur_u);
                    let v_str = kv_node_str(v);
                    if self
                        .banned_legacy
                        .contains(&format!("{}:{}>{}", kind.name(), u_str, v_str))
                        || (kind == ChainKind::Kv
                            && self.banned_legacy.contains(&format!("kv:*>{}", v_str)))
                    {
                        return;
                    }
                    if !self.banned_canon_legacy.is_empty() {
                        let vc_str: Rc<str> = match &self.twin_canon_str {
                            Some(canon) => canon
                                .get(&*v_str)
                                .map(|s| Rc::from(s.as_str()))
                                .unwrap_or_else(|| v_str.clone()),
                            None => v_str.clone(),
                        };
                        if self.banned_canon_legacy.contains(&format!(
                            "{}:{}>{}",
                            kind.name(),
                            u_str,
                            vc_str
                        )) || (kind == ChainKind::Kv
                            && self.banned_canon_legacy.contains(&format!("kv:*>{}", vc_str)))
                        {
                            return;
                        }
                    }
                }
            }
        }
        // 最初の一歩（入口方向）と最後の一歩（出口方向）が
        // 端点方向に反する遷移は使わない。
        if self.entry_needed && self.cur_u == self.from_id {
            let ok = match self.entry_cache.get(&v) {
                Some(&ok) => ok,
                None => {
                    let v_str = kv_node_str(v);
                    let step_path = [self.from.to_string(), v_str.to_string()];
                    let ok = entry_verdict(
                        self.store,
                        self.graph,
                        self.from,
                        &step_path,
                        self.entry_peer,
                        Some(self.vc),
                    ) != DirVerdict::Violation;
                    self.entry_cache.insert(v, ok);
                    ok
                }
            };
            if !ok {
                return;
            }
        }
        if self.exit_needed && Some(v) == self.to_id {
            let ok = match self.exit_cache.get(&self.cur_u) {
                Some(&ok) => ok,
                None => {
                    let to = self.trip_to.unwrap();
                    let u_str = kv_node_str(self.cur_u);
                    let step_path = [u_str.to_string(), to.to_string()];
                    let ok = exit_verdict(
                        self.store,
                        self.graph,
                        to,
                        &step_path,
                        Some(self.from),
                        Some(self.vc),
                    ) != DirVerdict::Violation;
                    self.exit_cache.insert(self.cur_u, ok);
                    ok
                }
            };
            if !ok {
                return;
            }
        }
        // b' の kv 遷移棄却は緩和カウントに入らない（従来は
        // apply_relax 自体が呼ばれなかった）。
        let state_id = match self.transition(kind, v, kv_net) {
            Some(id) => id,
            None => return,
        };
        self.relaxations += 1;
        let nd = self.cur_d + w;
        let map_key = (v, if self.b_prime_aware { state_id } else { 0 });
        match self.key_map.get(&map_key).copied() {
            Some(eid) => {
                if nd < self.entries[eid as usize].dist - 1e-9 {
                    self.entries[eid as usize].dist = nd;
                    self.entries[eid as usize].prev = Some((self.cur_k, kind));
                    self.entries[eid as usize].state = state_id;
                    self.heap_push(nd, eid);
                }
            }
            None => {
                let eid = self.entries.len() as u32;
                self.entries.push(KvEntry {
                    node: v,
                    state: state_id,
                    dist: nd,
                    prev: Some((self.cur_k, kind)),
                });
                self.key_map.insert(map_key, eid);
                self.heap_push(nd, eid);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn kv_explore(
    store: &Store,
    graph: Option<&Graph>,
    from: &str,
    // FIX69: Some のとき最後の一歩の出口方向フィルタを適用する
    // （宛先依存のためキャッシュ木では None）。
    trip_to: Option<&str>,
    vc: VehicleClass,
    mode: ComposeMode,
    b_prime_aware: bool,
    // FIX70: false では最初/最後の一歩判定と banned を無効化する。
    fallback: bool,
    // FIX70: 入口 peer（本来の OD 相手）。peer 符号が確定すれば
    // 最初の一歩の経路符号より優先する。出口 peer は from 自身。
    entry_peer: Option<&str>,
    region_of: &IndexMap<String, String, crate::types::FxBuildHasher>,
    portal_adj: &IndexMap<String, Vec<String>, crate::types::FxBuildHasher>,
    flat_members: &IndexMap<String, Vec<String>, crate::types::FxBuildHasher>,
    pair_net_of_kv: &dyn Fn(&str, &str) -> Option<String>,
    // pair_net 文脈（included_nets 構成）のキー。隣接・遷移
    // キャッシュの文脈分離に使う。
    extra_key: &str,
    // FIX69: 圧縮段で落ちた辺の禁止集合（`${kind}:${u}>${v}`）
    banned: &HashSet<String>,
) -> KvTree {
    kv_reset_caches_if_large(store.statics.id);
    // dir_verdict OFF時は旧 FIX70 意味論で fallback=false では
    // 最初/最後の一歩判定をしない。
    let step_filter_active = dir_filter_active(fallback);
    let statics_id = store.statics.id;
    let ctx_id = kv_ctx_id(statics_id, graph.map(|g| g.graph_id()), extra_key);
    let from_id = kv_intern_node(from);
    let to_id = trip_to.map(kv_intern_node);
    let start_state_id = if !b_prime_aware {
        0
    } else {
        match region_of.get(from) {
            Some(rf) if rf.starts_with("P:") => {
                kv_intern_state(&format_state_b(Some(&rf[2..]), from, ""))
            }
            _ => 0,
        }
    };

    // 双子同時ban（twin_ban）: ban辺の終点を双子群代表元へ寄せた集合。
    let twin_canon_str: Option<Rc<HashMap<String, String, FxBuildHasher>>> =
        if crate::flags::flags().twin_ban && !banned.is_empty() {
            graph.map(|g| twin_cluster_canonical(g))
        } else {
            None
        };
    let banned_canon_legacy: HashSet<String> = match &twin_canon_str {
        Some(canon) => banned
            .iter()
            .map(|b| match b.rsplit_once('>') {
                Some((head, tail)) => format!(
                    "{head}>{}",
                    canon.get(tail).map(|s| s.as_str()).unwrap_or(tail)
                ),
                None => b.clone(),
            })
            .collect(),
        None => HashSet::new(),
    };
    let banned_parsed = parse_banned(banned);
    let banned_canon_parsed = if banned_parsed.is_some() {
        parse_banned(&banned_canon_legacy)
    } else {
        None
    };
    // canon 側が解析できない場合は全体を legacy 照合に落とす。
    let (banned_parsed, banned_canon_parsed) =
        if banned_parsed.is_some() && banned_canon_parsed.is_none() && !banned_canon_legacy.is_empty()
        {
            (None, None)
        } else {
            (banned_parsed, banned_canon_parsed)
        };
    let twin_canon: Option<HashMap<u32, u32, FxBuildHasher>> = twin_canon_str.as_ref().map(|canon| {
        canon
            .iter()
            .map(|(k, v)| (kv_intern_node(k), kv_intern_node(v)))
            .collect()
    });
    // 同点正規化の救済段限定（tie_rescue）: banned再試行探索
    // （banned非空）でのみ heap 同点を (dist, ノード, 状態) の
    // 決定的順序で処理する。通常段・キャッシュ木（banned空）は
    // 従来どおり dist のみで比較し、答えは不変。
    let tie_active = crate::flags::flags().tie_rescue && !banned.is_empty();
    let entry_needed = step_filter_active
        && node_meta(store, from).and_then(|m| m.entry_dir).is_some();
    let exit_needed = step_filter_active
        && trip_to
            .map(|to| node_meta(store, to).and_then(|m| m.exit_dir).is_some())
            .unwrap_or(false);

    let mut ex = KvExplore {
        store,
        graph,
        from,
        from_id,
        to_id,
        trip_to,
        vc,
        b_prime_aware,
        entry_peer,
        region_of,
        tie_active,
        banned_parsed,
        banned_legacy: banned,
        banned_canon_parsed,
        banned_canon_legacy,
        twin_canon,
        twin_canon_str,
        entry_needed,
        exit_needed,
        entry_cache: HashMap::default(),
        exit_cache: HashMap::default(),
        entries: vec![KvEntry {
            node: from_id,
            state: start_state_id,
            dist: 0.0,
            prev: None,
        }],
        key_map: HashMap::default(),
        heap: Vec::new(),
        relaxations: 0,
        cur_k: 0,
        cur_d: 0.0,
        cur_u: from_id,
        cur_state: start_state_id,
        cur_prev_node: None,
        relevant: Vec::new(),
        relevant_canon: Vec::new(),
        diag: [0; 4],
    };
    ex.key_map.insert(
        (from_id, if b_prime_aware { start_state_id } else { 0 }),
        0,
    );
    ex.heap_push(0.0, 0);

    const MAX_POPS: i64 = 8000;
    const MAX_RELAX: i64 = 1_500_000;
    let mut pops: i64 = 0;
    let mut first_pop: HashMap<u32, u32, FxBuildHasher> = HashMap::default();

    while !ex.heap.is_empty() {
        // heapPop（TS と同一アルゴリズム。swap_remove(0) は末尾を根へ移す点で同一）
        let top = ex.heap.swap_remove(0);
        if !ex.heap.is_empty() {
            let mut i = 0usize;
            loop {
                let l = 2 * i + 1;
                let r = l + 1;
                let mut s = i;
                if l < ex.heap.len() && ex.heap_less(&ex.heap[l].clone(), &ex.heap[s].clone()) {
                    s = l;
                }
                if r < ex.heap.len() && ex.heap_less(&ex.heap[r].clone(), &ex.heap[s].clone()) {
                    s = r;
                }
                if s == i {
                    break;
                }
                ex.heap.swap(s, i);
                i = s;
            }
        }
        let (d, k) = top;
        if d > ex.entries[k as usize].dist {
            continue;
        }
        let u_id = ex.entries[k as usize].node;
        first_pop.entry(u_id).or_insert(k);
        // 宛先指定の再試行探索は宛先の初回popで確定するので打ち切る
        // （キャッシュ木は trip_to=None で全探索。答え不変）。
        if Some(u_id) == to_id {
            break;
        }
        pops += 1;
        if pops > MAX_POPS {
            break;
        }
        ex.cur_k = k;
        ex.cur_d = d;
        ex.cur_u = u_id;
        ex.cur_state = ex.entries[k as usize].state;
        ex.cur_prev_node = if b_prime_aware {
            ex.entries[k as usize]
                .prev
                .map(|(pk, _)| ex.entries[pk as usize].node)
        } else {
            None
        };
        ex.relevant = match &ex.banned_parsed {
            Some(edges) => relevant_banned(edges, u_id),
            None => Vec::new(),
        };
        ex.relevant_canon = match &ex.banned_canon_parsed {
            Some(edges) => relevant_banned(edges, u_id),
            None => Vec::new(),
        };
        let u_str = kv_node_str(u_id);

        // 緩和は適用順（ポータル→定額→グラフ→KV）を保つ。
        // ポータル
        let portal = kv_portal_adj(statics_id, u_id, &u_str, portal_adj);
        ex.diag[0] += portal.len() as u64;
        for &v in portal.iter() {
            ex.apply(v, 0.0, ChainKind::Portal, None);
        }
        // 定額ネットワーク内
        if let Some((fare, members)) = kv_flat_adj(store, statics_id, u_id, &u_str, vc, flat_members)
        {
            ex.diag[1] += members.len() as u64;
            for &v in members.iter() {
                if v != u_id {
                    ex.apply(v, fare, ChainKind::Flat, None);
                }
            }
        }
        // グラフ辺
        if let Some(g) = graph {
            let gadj = kv_graph_adj(g, u_id, &u_str, vc);
            ex.diag[2] += gadj.len() as u64;
            for &(v, w) in gadj.iter() {
                ex.apply(v, w, ChainKind::Graph, None);
            }
        }
        // KV 公表ペア
        let kvadj = kv_kv_adj(
            store,
            statics_id,
            ctx_id,
            u_id,
            &u_str,
            vc,
            mode,
            pair_net_of_kv,
        );
        ex.diag[3] += kvadj.len() as u64;
        for entry in kvadj.iter() {
            ex.apply(entry.v, entry.w, ChainKind::Kv, entry.kv_net);
        }

        if ex.relaxations > MAX_RELAX {
            break;
        }
    }
    KV_DIAG.with(|c| {
        let mut total = c.get();
        for i in 0..4 {
            total[i] += ex.diag[i];
        }
        c.set(total);
    });
    stats::add_count(4, pops as u64);
    stats::add_count(5, ex.relaxations as u64);
    KvTree {
        entries: ex.entries,
        first_pop,
    }
}

#[allow(clippy::too_many_arguments)]
fn kv_price_path(
    store: &Store,
    graph: Option<&Graph>,
    from: &str,
    to: &str,
    vc: VehicleClass,
    mode: ComposeMode,
    fallback: bool,
    apply_revisit_rule: bool,
    region_of: &IndexMap<String, String, crate::types::FxBuildHasher>,
    pair_net_of_kv: &dyn Fn(&str, &str) -> Option<String>,
    tree: &KvTree,
    final_key: u32,
) -> (Option<CompResult>, Option<String>) {
    // FIX69: 失敗時は禁止すべき辺（`${kind}:${u}>${v}`）を返す。
    let fixed = store.meta.fixed.as_ref();

    // ノード列の復元（entry id の prev 鎖を辿る。開始 entry は 0）
    let mut nodes_path: Vec<String> = Vec::new();
    let mut kinds: Vec<ChainKind> = Vec::new();
    {
        let mut cur = final_key;
        while cur != 0 {
            let entry = &tree.entries[cur as usize];
            let (p, kind) = match entry.prev {
                Some(x) => x,
                None => return (None, None),
            };
            nodes_path.push(kv_node_str(entry.node).to_string());
            kinds.push(kind);
            cur = p;
        }
        nodes_path.push(from.to_string());
        nodes_path.reverse();
        kinds.reverse();
    }

    // leg 列への圧縮と価格付け
    let mut legs: Vec<CompLeg> = Vec::new();
    // 各 leg の開始チェーン index（物理違反時の遷移 ban 用）
    let mut leg_starts: Vec<usize> = Vec::new();
    let mut i = 0usize;
    while i < kinds.len() {
        let a = nodes_path[i].clone();
        let kind = kinds[i];
        match kind {
            ChainKind::Graph => {
                let mut j = i;
                while j + 1 < kinds.len() && kinds[j + 1] == ChainKind::Graph {
                    j += 1;
                }
                let b = nodes_path[j + 1].clone();
                let g = match graph {
                    Some(g) => g,
                    None => return (None, None),
                };
                let mut leg = leg_fare(
                    store,
                    Some(g),
                    &a,
                    &b,
                    vc,
                    false,
                    false,
                    fallback,
                    EndpointDir {
                        entry_peer: if a == from { Some(to) } else { None },
                        exit_peer: if b == to { Some(from) } else { None },
                        etc_only: false,
                    },
                );
                // FIX70: 実経路価格付け代替は fallback=true のみ。
                if fallback && leg.is_none() {
                    // FIX69: legFare の候補再探索が失敗しても、実際の
                    // ノード列そのものは価格付けできる場合がある。
                    let run_path: Vec<String> = nodes_path[i..j + 2].to_vec();
                    // 方向制約ペアに触れる実経路は価格付けしない。
                    if g.path_uses_restricted_pair(&run_path) {
                        return (None, Some(format!("graph:{}>{}", a, nodes_path[i + 1])));
                    }
                    let run_steps = g.path_steps(&run_path);
                    let run_fares = composed_route_fare(store, g, &run_path, &run_steps, vc);
                    if run_fares.normal.is_some() || run_fares.etc.is_some() {
                        leg = Some(std::rc::Rc::new(LegResult {
                            fares: run_fares,
                            dist: js_round(g.path_distance(&run_path) * 10.0) / 10.0,
                            path: run_path,
                            steps: run_steps,
                            entry_sign: None,
                            exit_sign: None,
                        rescue: false,
                        }));
                    }
                }
                let leg = match leg {
                    Some(l) => l,
                    None => {
                        return (None, Some(format!("graph:{}>{}", a, nodes_path[i + 1])));
                    }
                };
                if mode == ComposeMode::Etc {
                    if leg.fares.etc.is_none() {
                        return (None, Some(format!("graph:{}>{}", a, nodes_path[i + 1])));
                    }
                } else if leg.fares.normal.is_none() {
                    return (None, Some(format!("graph:{}>{}", a, nodes_path[i + 1])));
                }
                leg_starts.push(i);
                if !push_leg_kv_chain(store, vc, region_of, &mut legs, CompLeg::new(leg, &a, &b)) {
                    return (None, None);
                }
                i = j + 1;
            }
            ChainKind::Kv => {
                let b = nodes_path[i + 1].clone();
                let pair = match store.pairs.get(&a, &b, vc) {
                    Some(p) => p,
                    None => return (None, Some(format!("kv:{a}>{b}"))),
                };
                if pair.n.is_none() && pair.e.is_none() {
                    return (None, Some(format!("kv:{a}>{b}")));
                }
                let pair_net = pair_net_of_kv(&a, &b);
                let leg = CompLeg {
                    leg: std::rc::Rc::new(LegResult {
                        fares: FareSet {
                            normal: pair.n,
                            etc: pair.e,
                            midnight: pair.m,
                            holiday: pair.h,
                        },
                        dist: leg_dist_km(store, graph, &a, &b, pair.d),
                        path: vec![a.clone(), b.clone()],
                        steps: Vec::new(),
                        entry_sign: None,
                        exit_sign: None,
                        rescue: false,
                    }),
                    from: a.clone(),
                    to: b.clone(),
                    flat_net: None,
                    pair_net,
                    portal: false,
                    entry_sign: None,
                    exit_sign: None,
                };
                // FIX69: ガードB' で落ちた場合はチェーン開始 leg を
                // 禁止して別ポータルからの次善経路を試す。
                // FIX69: 最終 leg で落ちた場合は接続ノード a への KV
                // 到達全般を、途中で落ちた場合は到達ノード b への KV
                // 到達全般を禁止し、別ポータル経由の到達に切り替える。
                let ban_edge = match legs.last() {
                    Some(last)
                        if last.pair_net.is_some() && last.flat_net.is_none() && !last.portal =>
                    {
                        if b == to {
                            format!("kv:*>{}", a)
                        } else {
                            format!("kv:*>{}", b)
                        }
                    }
                    _ => format!("kv:{a}>{b}"),
                };
                leg_starts.push(i);
                if !push_leg_kv_chain(store, vc, region_of, &mut legs, leg) {
                    return (None, Some(ban_edge));
                }
                i += 1;
            }
            ChainKind::Portal => {
                let b = nodes_path[i + 1].clone();
                leg_starts.push(i);
                legs.push(CompLeg {
                    leg: std::rc::Rc::new(LegResult {
                        fares: FareSet {
                            normal: Some(0.0),
                            etc: Some(0.0),
                            midnight: Some(0.0),
                            holiday: Some(0.0),
                        },
                        dist: 0.0,
                        path: vec![b.clone()],
                        steps: Vec::new(),
                        entry_sign: None,
                        exit_sign: None,
                        rescue: false,
                    }),
                    from: a,
                    to: b,
                    flat_net: None,
                    pair_net: None,
                    portal: true,
                    entry_sign: None,
                    exit_sign: None,
                });
                i += 1;
            }
            ChainKind::Flat => {
                let fixed = match fixed {
                    Some(f) => f,
                    None => return (None, None),
                };
                let net = match fixed.node_network.get(&a) {
                    Some(n) => n.clone(),
                    None => return (None, None),
                };
                let fare = match fixed.networks.get(&net).and_then(|n| n.fares[vc.idx()]) {
                    Some(f) => f,
                    None => return (None, None),
                };
                let mut j = i;
                while j + 1 < kinds.len() && kinds[j + 1] == ChainKind::Flat {
                    j += 1;
                }
                let leg = CompLeg {
                    leg: std::rc::Rc::new(LegResult {
                        fares: FareSet {
                            normal: Some(fare),
                            etc: Some(fare),
                            midnight: fixed.networks.get(&net).and_then(|n| n.fares_midnight[vc.idx()]),
                            holiday: fixed.networks.get(&net).and_then(|n| n.fares_holiday[vc.idx()]),
                        },
                        dist: leg_dist_km(store, graph, &a, &nodes_path[j + 1], None),
                        path: nodes_path[i..j + 2].to_vec(),
                        steps: Vec::new(),
                        entry_sign: None,
                        exit_sign: None,
                        rescue: false,
                    }),
                    from: a.clone(),
                    to: nodes_path[j + 1].clone(),
                    flat_net: Some(net),
                    pair_net: None,
                    portal: false,
                    entry_sign: None,
                    exit_sign: None,
                };
                leg_starts.push(i);
                if !push_leg_kv_chain(store, vc, region_of, &mut legs, leg) {
                    return (None, None);
                }
                i = j + 1;
            }
        }
    }
    if legs.is_empty() {
        return (None, None);
    }
    for leg in legs.iter_mut() {
        let (f, tt) = (leg.from.clone(), leg.to.clone());
        leg.entry_sign = leg_entry_sign(store, graph, &f, &tt, &leg.leg.path);
        leg.exit_sign = leg_exit_sign(store, graph, &f, &tt, &leg.leg.path);
    }
    let mut normal = Some(0.0);
    let mut etc = Some(0.0);
    let mut midnight = Some(0.0);
    let mut holiday = Some(0.0);
    let mut dist_sum = 0.0;
    let mut path: Vec<String> = vec![from.to_string()];
    // path 各位置が属する leg index（物理違反の遷移 ban 用）
    let mut path_leg: Vec<usize> = vec![0];
    for (leg_idx, leg) in legs.iter().enumerate() {
        normal = sum_nullable(normal, leg.leg.fares.normal);
        etc = sum_nullable(etc, leg.leg.fares.etc);
        midnight = sum_nullable(midnight, leg.leg.fares.midnight);
        holiday = sum_nullable(holiday, leg.leg.fares.holiday);
        dist_sum += leg.leg.dist;
        let tail: &[String] = if leg.leg.path.first().map(|s| s.as_str()) == Some(leg.from.as_str()) {
            &leg.leg.path[1..]
        } else {
            &leg.leg.path
        };
        path.extend_from_slice(tail);
        path_leg.extend(std::iter::repeat(leg_idx).take(tail.len()));
    }
    // 物理検査（区間連結後の経路で判定）。違反候補は採用せず、
    // 違反遷移が属する leg の開始遷移を ban して再試行に回す。
    // ban 単位は辺そのものではなく進入遷移（leg 開始の
    // kind:u>v）で、正しい経路まで消さないため。救済候補も
    // この検査を通らなければ採用しない。
    if let Some(g) = graph {
        // 物理検査はフラグ physical_check で切れる。違反時は
        // その leg の開始遷移を禁止して再試行させるため、
        // physical_ok ではなく違反位置が要る。
        if let Some((pos, _kind)) = if crate::flags::flags().physical_check {
            g.physical_violation(&path)
        } else {
            None
        } {
            let leg_idx = path_leg.get(pos).copied().unwrap_or(0);
            let start = leg_starts.get(leg_idx).copied().unwrap_or(0);
            if start + 1 < nodes_path.len() {
                return (
                    None,
                    Some(format!(
                        "{}:{}>{}",
                        kinds[start].name(),
                        nodes_path[start],
                        nodes_path[start + 1]
                    )),
                );
            }
            return (None, None);
        }
    } else if !physical_ok(None, &path) {
        return (None, None);
    }
    // 経路全体の方向違反の最終確認（端点判定・折り返し不可・
    // 跳躍展開の端点通過）。違反した場合はその leg の開始遷移を
    // 禁止して次善チェーンを再試行する（banned 再試行）。
    // 方向判定修正: fallback の有無によらず判定する。
    let ban_for_leg = |leg_idx: usize| -> Option<String> {
        let start = leg_starts.get(leg_idx).copied().unwrap_or(0);
        if start + 1 < nodes_path.len() {
            Some(format!(
                "{}:{}>{}",
                kinds[start].name(),
                nodes_path[start],
                nodes_path[start + 1]
            ))
        } else {
            None
        }
    };
    for i in 1..legs.len() {
        if leg_reversal_infeasible(store, &legs[i - 1], &legs[i]) {
            return (None, ban_for_leg(i));
        }
    }
    if dir_filter_active(fallback) {
        if let Some((pos, _kind)) =
            path_direction_violation(store, graph, from, to, &path, apply_revisit_rule, Some(vc))
        {
            let leg_idx = path_leg.get(pos).copied().unwrap_or(0);
            return (None, ban_for_leg(leg_idx));
        }
    }
    // 成功時も最終 leg 開始遷移を返す。候補収集（candidate_pool_fix）
    // で採用候補の最終接近を禁止して次善候補を探すため。従来経路は
    // 成功時に ban を使わないため挙動不変。
    let final_ban = ban_for_leg(legs.len() - 1);
    (
        Some(CompResult {
            fares: FareSet {
                normal,
                etc,
                midnight,
                holiday,
            },
            dist: js_round(dist_sum * 10.0) / 10.0,
            path,
            legs,
        }),
        final_ban,
    )
}

fn push_leg_kv_chain(
    store: &Store,
    vc: VehicleClass,
    region_of: &IndexMap<String, String, crate::types::FxBuildHasher>,
    legs: &mut Vec<CompLeg>,
    leg: CompLeg,
) -> bool {
    if let Some(net) = &leg.pair_net {
        if let Some(last) = legs.last() {
            if last.pair_net.as_ref() == Some(net) {
                let from_dual =
                    region_of.get(&last.from).map(|s| s.as_str()) != Some(format!("P:{net}").as_str());
                if !from_dual {
                    let direct = store.pairs.get(&last.from, &leg.to, vc);
                    if direct.is_none()
                        || (direct.unwrap().n.is_none() && direct.unwrap().e.is_none())
                    {
                        return false;
                    }
                }
            }
        }
    }
    legs.push(leg);
    true
}

type EffectiveNodeFn<'a> = &'a dyn Fn(&str, &str) -> Option<String>;

// 状態文字列は従来形式のまま（"{net}\u1{start}\u2{used_csv}" 等）。
// 高速化のため借用パースし、変化しない場合は確保しない。
struct ParsedState<'a> {
    net: Option<&'a str>,
    start: &'a str,
    used_csv: &'a str,
}

fn parse_state_b(st: &str) -> ParsedState<'_> {
    let (chain_part, used_part) = match st.find('\u{2}') {
        Some(sep) => (&st[..sep], &st[sep + 1..]),
        None => (st, ""),
    };
    if chain_part.is_empty() {
        return ParsedState {
            net: None,
            start: "",
            used_csv: used_part,
        };
    }
    let sep = chain_part.find('\u{1}').unwrap();
    ParsedState {
        net: Some(&chain_part[..sep]),
        start: &chain_part[sep + 1..],
        used_csv: used_part,
    }
}

fn format_state_b(net: Option<&str>, start: &str, used_csv: &str) -> String {
    let chain = match net {
        None => String::new(),
        Some(n) => format!("{n}\u{1}{start}"),
    };
    if chain.is_empty() && used_csv.is_empty() {
        String::new()
    } else {
        format!("{chain}\u{2}{used_csv}")
    }
}

fn used_insert_csv(used_csv: &str, net: &str) -> String {
    if used_csv.is_empty() {
        return net.to_string();
    }
    let mut out = String::with_capacity(used_csv.len() + net.len() + 1);
    let mut inserted = false;
    for part in used_csv.split(',') {
        if part == net {
            return used_csv.to_string();
        }
        if !inserted && net < part {
            if !out.is_empty() {
                out.push(',');
            }
            out.push_str(net);
            inserted = true;
        }
        if !out.is_empty() {
            out.push(',');
        }
        out.push_str(part);
    }
    if !inserted {
        out.push(',');
        out.push_str(net);
    }
    out
}

fn used_contains_csv(used_csv: &str, net: &str) -> bool {
    !used_csv.is_empty() && used_csv.split(',').any(|p| p == net)
}

#[allow(dead_code)] // 文字列版の参照実装（直接計算版 transition と等価）
fn hop_state<'a>(
    st: &'a str,
    u: &str,
    v: &str,
    effective_node: EffectiveNodeFn,
) -> std::borrow::Cow<'a, str> {
    let c = parse_state_b(st);
    let net = match c.net {
        None => return std::borrow::Cow::Borrowed(st),
        Some(n) => n,
    };
    let eu = effective_node(u, net);
    let ev = effective_node(v, net);
    if eu.is_some() && eu == ev {
        return std::borrow::Cow::Borrowed(st);
    }
    let used = used_insert_csv(c.used_csv, net);
    std::borrow::Cow::Owned(format_state_b(None, "", &used))
}

#[allow(dead_code)] // 文字列版の参照実装（直接計算版 transition と等価）
fn flat_state(st: &str) -> std::borrow::Cow<'_, str> {
    let c = parse_state_b(st);
    match c.net {
        None => std::borrow::Cow::Borrowed(st),
        Some(net) => {
            let used = used_insert_csv(c.used_csv, net);
            std::borrow::Cow::Owned(format_state_b(None, "", &used))
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[allow(dead_code)] // 文字列版の参照実装（直接計算版 transition と等価）
fn kv_state_next<'a>(
    store: &Store,
    vc: VehicleClass,
    st: &'a str,
    u: &str,
    v: &str,
    region_of: &IndexMap<String, String, crate::types::FxBuildHasher>,
    net_node_sets: &IndexMap<String, HashSet<String, FxBuildHasher>, FxBuildHasher>,
    effective_node: EffectiveNodeFn,
    // pair_net_of_kv(u, v) の値（隣接キャッシュ構築時に確定済み）
    pair_net: Option<&str>,
) -> Option<std::borrow::Cow<'a, str>> {
    let c = parse_state_b(st);
    let mut used_csv: std::borrow::Cow<'_, str> = std::borrow::Cow::Borrowed(c.used_csv);
    if let Some(net) = c.net {
        let eu = effective_node(u, net);
        let ev = effective_node(v, net);
        if let (Some(_eu), Some(ev)) = (eu, ev) {
            if matches!(region_of.get(c.start), Some(r) if r.len() == net.len() + 2 && r.starts_with("P:") && &r[2..] == net) {
                let direct_entry = store
                    .pairs
                    .outs_of(c.start)
                    .and_then(|outs| outs.iter().find(|(to, _)| to == &ev))
                    .and_then(|(_, classes)| classes[vc.idx()]);
                match direct_entry {
                    None => return None,
                    Some(e) if e.mirror || (e.n.is_none() && e.e.is_none()) => return None,
                    _ => {}
                }
            }
            return Some(std::borrow::Cow::Borrowed(st));
        }
        used_csv = std::borrow::Cow::Owned(used_insert_csv(c.used_csv, net));
    }
    let mut net = pair_net.map(|s| s.to_string());
    if net.is_none() {
        for cand in net_node_sets.keys() {
            if effective_node(u, cand).is_some() && effective_node(v, cand).is_some() {
                net = Some(cand.clone());
                break;
            }
        }
    }
    let net = match net {
        None => return Some(std::borrow::Cow::Owned(format_state_b(None, "", &used_csv))),
        Some(n) => n,
    };
    if used_contains_csv(&used_csv, &net) {
        return None;
    }
    match effective_node(u, &net) {
        None => Some(std::borrow::Cow::Owned(format_state_b(None, "", &used_csv))),
        Some(s0) => Some(std::borrow::Cow::Owned(format_state_b(
            Some(&net),
            &s0,
            &used_csv,
        ))),
    }
}

fn comp_to_body(store: &Store, graph: Option<&Graph>, comp: CompResult, vc: VehicleClass) -> FareBody {
    let basis_normal = comp.fares.normal.is_some();
    let mut breakdown: Vec<BreakdownRow> = Vec::new();
    for leg in &comp.legs {
        let share = if basis_normal {
            leg.leg.fares.normal
        } else {
            leg.leg.fares.etc
        }
        .unwrap_or(0.0);
        if leg.portal {
            // ポータル leg は0円の接続点で表示行は作らない。ただし料金を
            // 持つ場合は内訳から落とさず行に含める（合計不変条件のため）。
            if share != 0.0 {
                breakdown.extend(breakdown_for_leg(
                    store, graph, &leg.from, &leg.to, share, leg.leg.dist, vc, None,
                ));
            }
            continue;
        }
        if let Some(flat_net) = &leg.flat_net {
            breakdown.push(breakdown_row(store, flat_net, leg.leg.dist, share, Some(&leg.from)));
        } else if let Some(pair_net) = &leg.pair_net {
            // company_id は路線（ネットワーク）の正規会社。leg 起点ノードの
            // 会社を流用すると接続先他社（NEXCO 等）になって不一致になる。
            breakdown.push(breakdown_row(store, pair_net, leg.leg.dist, share, Some(&leg.from)));
        } else {
            // steps がある leg は steps から、無い leg（KV 公表ペア等）は
            // 共有ネットワーク/両端路線の行で代表させる。料金0の leg も
            // km を内訳に残すため行を落とさない。
            breakdown.extend(breakdown_for_leg(
                store,
                graph,
                &leg.from,
                &leg.to,
                share,
                leg.leg.dist,
                vc,
                Some(&leg.leg.steps),
            ));
        }
    }
    FareBody {
        source: "computed",
        distance_km: Some(comp.dist),
        fares: comp.fares,
        breakdown,
        passed: comp
            .path
            .iter()
            .map(|id| (id.clone(), node_name(store, graph, id)))
            .collect(),
    }
}

pub mod stats {
    use std::cell::RefCell;
    thread_local! {
        pub static STAGES: RefCell<[u128; 12]> = const { RefCell::new([0; 12]) };
        pub static COUNTS: RefCell<[u64; 12]> = const { RefCell::new([0; 12]) };
    }
    pub fn add_count(stage: usize, n: u64) {
        COUNTS.with(|c| c.borrow_mut()[stage] += n);
    }
    pub fn add(stage: usize, ns: u128) {
        STAGES.with(|s| s.borrow_mut()[stage] += ns);
        COUNTS.with(|c| c.borrow_mut()[stage] += 1);
    }
    pub fn report() -> String {
        let names = ["leg_direct","compose","kv_chain","compose_multi","kv_pops","kv_relax","candidate_paths","composed_route_fare","dijkstra","greedy_ub","dist_to","k_shortest"];
        let mut out = String::new();
        STAGES.with(|s| {
            COUNTS.with(|c| {
                for i in 0..12 {
                    out.push_str(&format!("{}: {:.2}s x{}  ", names[i], s.borrow()[i] as f64/1e9, c.borrow()[i]));
                }
            })
        });
        out.push_str(&super::kv_cache_stats());
        out
    }
}

/// 端点に方向制限があり、peer 符号で許可方向と確定しない OD か。
/// 救済・再試行候補が許可方向から大回りで接近するのを防ぐゲート。
fn endpoint_direction_restricted(
    store: &Store,
    graph: Option<&Graph>,
    from: &str,
    to: &str,
) -> bool {
    let entry_restricted = (crate::flags::flags().endpoint_portal_block
        && node_meta(store, from)
            .map(|m| !m.entry_blocked_hops.is_empty())
            .unwrap_or(false))
        || node_meta(store, from).and_then(|m| m.entry_dir).is_some()
        && entry_peer_decision(store, graph, from, Some(to)) != Some(true);
    let exit_restricted = (crate::flags::flags().endpoint_portal_block
        && node_meta(store, to)
            .map(|m| !m.exit_blocked_hops.is_empty())
            .unwrap_or(false))
        || node_meta(store, to).and_then(|m| m.exit_dir).is_some()
            && exit_peer_decision(store, graph, to, Some(from)) != Some(true);
    entry_restricted || exit_restricted
}

fn get_fare_inner(
    store: &Store,
    graph: Option<&Graph>,
    from: &str,
    to: &str,
    vc: VehicleClass,
    fallback: bool,
    // ETC16: 直接 leg の辺禁止生成の発動条件（TS 同一）。
    etc_only: bool,
    // 最終段救済のみ: 全段無回答だったトップレベル OD に対して
    // banned 再試行付き kv_chain だけを試す（部分区間では使わない）。
    rescue_only: bool,
) -> FareResult {
    let known_from = store.meta.node_by_id.contains_key(from)
        || graph.map(|g| g.node_meta.contains_key(from)).unwrap_or(false);
    let known_to = store.meta.node_by_id.contains_key(to)
        || graph.map(|g| g.node_meta.contains_key(to)).unwrap_or(false);
    if !known_from || !known_to {
        return FareResult::Err(format!(
            "unknown_node: {}",
            if !known_from { from } else { to }
        ));
    }
    if from == to {
        return FareResult::Ok(FareBody {
            source: "computed",
            distance_km: Some(0.0),
            fares: FareSet {
                normal: Some(0.0),
                etc: Some(0.0),
                midnight: Some(0.0),
                holiday: if vc == VehicleClass::Light || vc == VehicleClass::Ordinary {
                    Some(0.0)
                } else {
                    None
                },
            },
            breakdown: Vec::new(),
            passed: vec![(from.to_string(), node_name(store, graph, from))],
        });
    }

    if rescue_only {
        if !crate::flags::flags().final_rescue {
            return FareResult::Err("no_route_in_graph".to_string());
        }
        let comp = compose_kv_chain(store, graph, from, to, vc, fallback, true, true);
        if let Some(comp) = comp {
            if comp.fares.normal.is_some() || comp.fares.etc.is_some() {
                let body = comp_to_body(store, graph, comp, vc);
                if body_physical_ok(graph, &body) {
                    return FareResult::Ok(body);
                }
            }
        }
        return FareResult::Err("no_route_in_graph".to_string());
    }

    // 1. KV ペア表引き（FIX79 ミラー含む直接引き）
    let pair = store.pairs.get_direct(from, to, vc);
    if let Some(pair) = pair {
        if pair.n.is_some() || pair.e.is_some() {
            let mut passed = vec![
                (from.to_string(), node_name(store, graph, from)),
                (to.to_string(), node_name(store, graph, to)),
            ];
            let mut steps: Vec<Step> = Vec::new();
            let mut graph_dist = 0.0;
            if let Some(g) = graph {
                let sp = g.shortest_path(from, to).and_then(|(d, pth)| {
                    if path_uses_route7(&pth) && !endpoint_dir_ok(store, graph, from, to, &pth, Some(vc)) {
                        route7_banned_shortest(g, from, to).or(Some((d, pth)))
                    } else {
                        Some((d, pth))
                    }
                });
                if let Some((sp_dist, sp_path)) = sp {
                    passed = sp_path
                        .iter()
                        .map(|id| (id.clone(), node_name(store, graph, id)))
                        .collect();
                    steps = g.path_steps(&sp_path);
                    graph_dist = js_round(sp_dist * 10.0) / 10.0;
                }
            }
            // 距離はペア表 d → グラフ最短距離 → 座標補完（TS と同一）。
            let published_dist = match pair.d {
                Some(d) if d > 0.0 => d,
                _ if graph_dist > 0.0 => graph_dist,
                _ => est_dist_km(store, from, to),
            };
            // 内訳は通過 steps から合成する（従来は空で、表示側が空ラベル行を
            // 作る原因になっていた。例: 東京→御殿場）。steps が無い公表ペア
            // （ペアネットワーク等）は共有ネットワーク/両端路線の行で代表させる。
            // 基準料金は normal、ETC のみの公表ペアでは etc（以下同様）。
            let basis = pair.n.or(pair.e).or(pair.m).or(pair.h).unwrap_or(0.0);
            // 端点方向に反する接近しか示せない公表ペアは返さず、
            // 代替経路（次善探索）を試す。方向判定修正:
            // fallback の有無によらず経路全体の方向違反で判定。
            let passed_ids: Vec<String> = passed.iter().map(|(id, _)| id.clone()).collect();
            if (!dir_filter_active(fallback)
                || path_direction_violation(store, graph, from, to, &passed_ids, fallback, Some(vc))
                    .is_none())
                && physical_ok(graph, &passed_ids)
            {
                return FareResult::Ok(FareBody {
                source: "published",
                distance_km: Some(published_dist),
                fares: FareSet {
                    normal: pair.n,
                    etc: pair.e,
                    midnight: pair.m,
                    holiday: pair.h,
                },
                breakdown: breakdown_for_leg(
                    store,
                    graph,
                    from,
                    to,
                    basis,
                    published_dist,
                    vc,
                    Some(&steps),
                ),
                passed,
                });
            }
        }
        // 1.5 ETC Uターン料金のみ
        if pair.n.is_none() && pair.e.is_none() {
            if let Some(uturn) = pair.etc_uturn_fare {
                let uturn_dist = leg_dist_km(store, graph, from, to, pair.d);
                return FareResult::Ok(FareBody {
                    source: "published",
                    distance_km: Some(uturn_dist),
                    fares: FareSet {
                        normal: None,
                        etc: Some(uturn),
                        midnight: None,
                        holiday: None,
                    },
                    // ETC 基準で内訳を合成する（passed は方向判定に影響するため
                    // 従来どおり両端のみとし、steps では補完しない）。
                    breakdown: breakdown_for_leg(
                        store,
                        graph,
                        from,
                        to,
                        uturn,
                        uturn_dist,
                        vc,
                        None,
                    ),
                    passed: vec![
                        (from.to_string(), node_name(store, graph, from)),
                        (to.to_string(), node_name(store, graph, to)),
                    ],
                });
            }
        }
    }

    let fixed = store.meta.fixed.as_ref();
    // 2. 定額ネットワーク
    if let Some(fixed) = fixed {
        let net_from = fixed.node_network.get(from);
        let net_to = fixed.node_network.get(to);
        if let (Some(nf), Some(nt)) = (net_from, net_to) {
            if nf == nt {
                if let Some(net) = fixed.networks.get(nf) {
                    if let Some(fare) = net.fares[vc.idx()] {
                        let mut distance = 0.0;
                        let mut passed = vec![
                            (from.to_string(), node_name(store, graph, from)),
                            (to.to_string(), node_name(store, graph, to)),
                        ];
                        if let Some(g) = graph {
                            let sp = g.shortest_path(from, to).and_then(|(d, pth)| {
                                if path_uses_route7(&pth)
                                    && !endpoint_dir_ok(store, graph, from, to, &pth, Some(vc))
                                {
                                    route7_banned_shortest(g, from, to).or(Some((d, pth)))
                                } else {
                                    Some((d, pth))
                                }
                            });
                            if let Some((sp_dist, sp_path)) = sp {
                                distance = js_round(sp_dist * 10.0) / 10.0;
                                passed = sp_path
                                    .iter()
                                    .map(|id| (id.clone(), node_name(store, graph, id)))
                                    .collect();
                            }
                        }
                        if distance <= 0.0 {
                            distance = est_dist_km(store, from, to);
                        }
                        // 方向違反なら返さず代替経路を試す。
                        let passed_ids: Vec<String> =
                            passed.iter().map(|(id, _)| id.clone()).collect();
                        if (!dir_filter_active(fallback)
                            || path_direction_violation(
                                store,
                                graph,
                                from,
                                to,
                                &passed_ids,
                                fallback,
                                Some(vc),
                            )
                            .is_none())
                            && physical_ok(graph, &passed_ids)
                        {
                            return FareResult::Ok(FareBody {
                            source: "flat",
                            distance_km: Some(distance),
                            fares: FareSet {
                                normal: Some(fare),
                                etc: Some(fare),
                                midnight: net.fares_midnight[vc.idx()],
                                holiday: net.fares_holiday[vc.idx()],
                            },
                            // 定額ネットワーク行として内訳を作る（従来は空）。
                            breakdown: breakdown_for_leg(
                                store,
                                graph,
                                from,
                                to,
                                fare,
                                distance,
                                vc,
                                None,
                            ),
                            passed,
                            });
                        }
                    }
                }
            }
        }
    }

    // 2.5 ゲートウェイ経由
    if let Some(fixed) = fixed {
        if let Some(gateways) = &fixed.gateways {
            let net_from = fixed.node_network.get(from).cloned();
            let net_to = fixed.node_network.get(to).cloned();
            if net_from != net_to {
                let gw_from: Vec<FixedGateway> = net_from
                    .as_ref()
                    .and_then(|n| gateways.get(n))
                    .cloned()
                    .unwrap_or_default();
                let gw_to: Vec<FixedGateway> = net_to
                    .as_ref()
                    .and_then(|n| gateways.get(n))
                    .cloned()
                    .unwrap_or_default();
                let flat_from: Option<f64> = if net_from.is_some() && !gw_from.is_empty() {
                    fixed
                        .networks
                        .get(net_from.as_ref().unwrap())
                        .and_then(|n| n.fares[vc.idx()])
                } else {
                    None
                };
                let flat_to: Option<f64> = if net_to.is_some() && !gw_to.is_empty() {
                    fixed
                        .networks
                        .get(net_to.as_ref().unwrap())
                        .and_then(|n| n.fares[vc.idx()])
                } else {
                    None
                };
                if flat_from.is_some() || flat_to.is_some() {
                    // (graph_node, flat_node) の組。flat_node は定額部分の
                    // 距離補完（座標）に使う。
                    let from_points: Vec<(String, String)> = if flat_from.is_some() {
                        gw_from
                            .iter()
                            .map(|g| (g.graph_node.clone(), g.node.clone()))
                            .collect()
                    } else {
                        vec![(from.to_string(), from.to_string())]
                    };
                    let to_points: Vec<(String, String)> = if flat_to.is_some() {
                        gw_to
                            .iter()
                            .map(|g| (g.graph_node.clone(), g.node.clone()))
                            .collect()
                    } else {
                        vec![(to.to_string(), to.to_string())]
                    };
                    // 組み合わせ選択。ETC優先時は辞書式キー
                    // （ETC→通常→距離）、通常優先時（旧意味論）は
                    // 通常合計のみ。定額部分は通常・ETC同額のため
                    // leg 料金に加算して比較する。
                    let mut best_combo: Option<(
                        std::rc::Rc<LegResult>,
                        f64,
                        (f64, f64, f64),
                        String,
                        String,
                    )> = None;
                    for ga in &from_points {
                        for gb in &to_points {
                            let leg = match leg_fare(
                                store,
                                graph,
                                &ga.0,
                                &gb.0,
                                vc,
                                true,
                                false,
                                fallback,
                                EndpointDir {
                                    entry_peer: if ga.0 == from { Some(to) } else { None },
                                    exit_peer: if gb.0 == to { Some(from) } else { None },
                                    etc_only: false,
                                },
                            ) {
                                Some(l) => l,
                                None => continue,
                            };
                            // 端点方向に反する組み合わせは除外し、
                            // 次のゲートウェイ組み合わせを試す。
                            {
                                let mut ids: Vec<String> = vec![from.to_string()];
                                ids.extend(leg.path.iter().cloned());
                                ids.push(to.to_string());
                                if dir_filter_active(fallback)
                                    && path_direction_violation(
                                        store, graph, from, to, &ids, fallback, Some(vc),
                                    )
                                    .is_some()
                                {
                                    continue;
                                }
                            }
                            // 物理検査: leg 経路自体の違反は除外する
                            // （連結後の再訪は返却前にも検査する）。
                            if !physical_ok(graph, &leg.path) {
                                continue;
                            }
                            // 物理検査: leg 経路自体の違反は除外する。
                            if !physical_ok(graph, &leg.path) {
                                continue;
                            }
                            let leg_normal = match leg.fares.normal {
                                Some(n) => n,
                                None => continue,
                            };
                            let total = flat_from.unwrap_or(0.0) + leg_normal + flat_to.unwrap_or(0.0);
                            let combo_fares = FareSet {
                                normal: Some(total),
                                etc: leg
                                    .fares
                                    .etc
                                    .map(|e| flat_from.unwrap_or(0.0) + e + flat_to.unwrap_or(0.0)),
                                midnight: None,
                                holiday: None,
                            };
                            let key = if etc_priority() {
                                fare_key(&combo_fares, leg.dist)
                            } else {
                                (total, f64::INFINITY, f64::INFINITY)
                            };
                            if best_combo
                                .as_ref()
                                .map(|(_, _, k, _, _)| key < *k)
                                .unwrap_or(true)
                            {
                                best_combo =
                                    Some((leg, total, key, ga.1.clone(), gb.1.clone()));
                            }
                        }
                    }
                    if let Some((leg, total, _key, flat_from_node, flat_to_node)) = best_combo {
                        // FIX68: 定額部分の深夜/休日料金が登録されていれば合成
                        let flat_slot = |midnight: bool| -> Option<f64> {
                            let pick = |net: &Option<String>, present: bool| -> Option<f64> {
                                if !present {
                                    return Some(0.0);
                                }
                                let n = fixed.networks.get(net.as_ref()?)?;
                                if midnight { n.fares_midnight[vc.idx()] } else { n.fares_holiday[vc.idx()] }
                            };
                            Some(pick(&net_from, flat_from.is_some())? + pick(&net_to, flat_to.is_some())?)
                        };
                        let fares = FareSet {
                            normal: Some(total),
                            etc: leg
                                .fares
                                .etc
                                .map(|e| flat_from.unwrap_or(0.0) + e + flat_to.unwrap_or(0.0)),
                            midnight: match (flat_slot(true), leg.fares.midnight) {
                                (Some(a), Some(b)) => Some(a + b),
                                _ => None,
                            },
                            holiday: match (flat_slot(false), leg.fares.holiday) {
                                (Some(a), Some(b)) => Some(a + b),
                                _ => None,
                            },
                        };
                        // 定額部分の距離は座標補完（従来は0kmで
                        // distance_km からも欠けていた）。
                        let flat_from_dist = if flat_from.is_some() {
                            est_dist_km(store, from, &flat_from_node).max(0.1)
                        } else {
                            0.0
                        };
                        let flat_to_dist = if flat_to.is_some() {
                            est_dist_km(store, &flat_to_node, to).max(0.1)
                        } else {
                            0.0
                        };
                        let mut breakdown: Vec<BreakdownRow> = Vec::new();
                        if let (Some(ff), Some(nf)) = (flat_from, &net_from) {
                            breakdown.push(breakdown_row(
                                store,
                                nf,
                                flat_from_dist,
                                ff,
                                Some(from),
                            ));
                        }
                        // leg の内訳: steps が無い公表ペア leg や通常料金0の leg でも
                        // 行を落とさない（従来は leg 料金分が内訳合計から欠けた）。
                        if let Some(ln) = leg.fares.normal {
                            let leg_from = leg.path.first().cloned().unwrap_or_default();
                            let leg_to = leg.path.last().cloned().unwrap_or_default();
                            breakdown.extend(breakdown_for_leg(
                                store,
                                graph,
                                &leg_from,
                                &leg_to,
                                ln,
                                leg.dist,
                                vc,
                                Some(&leg.steps),
                            ));
                        }
                        if let (Some(ft), Some(nt)) = (flat_to, &net_to) {
                            breakdown.push(breakdown_row(
                                store,
                                nt,
                                flat_to_dist,
                                ft,
                                Some(to),
                            ));
                        }
                        let mut passed_ids: Vec<String> = vec![from.to_string()];
                        for id in &leg.path {
                            if passed_ids.last().map(|s| s.as_str()) != Some(id.as_str()) {
                                passed_ids.push(id.clone());
                            }
                        }
                        if passed_ids.last().map(|s| s.as_str()) != Some(to) {
                            passed_ids.push(to.to_string());
                        }
                        if !physical_ok(graph, &passed_ids) {
                            // 連結で再訪等が生じた組み合わせは採用せず
                            // 後段に回す（best_combo の次善は試さない）。
                        } else {
                        return FareResult::Ok(FareBody {
                            source: "computed",
                            distance_km: Some(
                                js_round((flat_from_dist + leg.dist + flat_to_dist) * 10.0)
                                    / 10.0,
                            ),
                            fares,
                            breakdown,
                            passed: passed_ids
                                .iter()
                                .map(|id| (id.clone(), node_name(store, graph, id)))
                                .collect(),
                        });
                        }
                    }
                }
            }
        }
    }

    let try_composition = |allow_multi: bool| -> Option<FareBody> {
        let _t = std::time::Instant::now();
        let comp = compose_across_regions(store, graph, from, to, vc, allow_multi, fallback);
        stats::add(if allow_multi { 3 } else { 1 }, _t.elapsed().as_nanos());
        let comp = comp?;
        if (comp.fares.normal.is_some() || comp.fares.etc.is_some())
            && physical_ok(graph, &comp.path)
        {
            Some(comp_to_body(store, graph, comp, vc))
        } else {
            None
        }
    };
    // allow_retry=false が通常探索（kv初期チェーン）、true が
    // banned再試行（救済）。救済は通常探索が全て無回答のときに
    // だけ呼ぶ（下記）。通常探索の回答を救済結果で置換しない。
    let try_kv_chain = |allow_retry: bool| -> Option<FareBody> {
        let _t = std::time::Instant::now();
        let comp = compose_kv_chain(store, graph, from, to, vc, fallback, allow_retry, false);
        stats::add(2, _t.elapsed().as_nanos());
        let comp = comp?;
        if (comp.fares.normal.is_some() || comp.fares.etc.is_some())
            && physical_ok(graph, &comp.path)
        {
            Some(comp_to_body(store, graph, comp, vc))
        } else {
            None
        }
    };

    // 通常探索同士（kv初期チェーンと composition(true)）の比較。
    // 基準は ETC優先時（ETC→通常→距離）、通常優先時（旧意味論）
    // は通常→ETC（距離なし）。同点は kv 側を残す。
    // banned再試行（救済）はこの比較には参加しない: 救済候補が
    // composition(true) の既存回答を押しのける形（86fd497 の
    // 比較採用）は、救済の効果を無回答ODに限定して差分を裁定
    // できるよう廃止した。代償として、再試行候補の方が安かった
    // OD（72f ablation で旧クリーン値上げ25件・null化2件と
    // 計測された型）は composition(true) の回答に戻る。
    let pick_kv_or_comp = |kv: Option<FareBody>, comp: Option<FareBody>| -> Option<FareBody> {
        match (kv, comp) {
            (Some(k), Some(c)) => {
                let key = |b: &FareBody| {
                    if etc_priority() {
                        fare_key(&b.fares, b.distance_km.unwrap_or(f64::INFINITY))
                    } else {
                        (
                            b.fares.normal.unwrap_or(f64::INFINITY),
                            b.fares.etc.unwrap_or(f64::INFINITY),
                            f64::INFINITY,
                        )
                    }
                };
                if key(&k) <= key(&c) { Some(k) } else { Some(c) }
            }
            (k, c) => k.or(c),
        }
    };

    // normal_pool_fix: 通常段の候補（composition(false) /
    // kv初期チェーン / composition(true)）を最初勝ちでなく
    // fare_key で比較して選ぶ。救済は従来どおり全段無回答時のみ
    // （既存回答を救済で置換しない構造は維持）。
    let pick_normal_stages = |try_composition: &dyn Fn(bool) -> Option<FareBody>,
                              try_kv_chain: &dyn Fn(bool) -> Option<FareBody>|
     -> Option<FareBody> {
        if !normal_pool_fix() {
            if let Some(body) = try_composition(false) {
                trace_stage("stage_comp_false", Some(&body.fares), body.distance_km);
                return Some(body);
            }
            return pick_kv_or_comp(try_kv_chain(false), try_composition(true));
        }
        let cands = [
            ("stage_comp_false", try_composition(false)),
            ("stage_kv_false", try_kv_chain(false)),
            ("stage_comp_true", try_composition(true)),
        ];
        // 大回りガードは候補段階でも効かせる: 復活大回り候補が
        // 最安でも、他候補があればそちらを選ぶ（最終回答で落として
        // 無回答化するより次善回答を残す）。全候補が大回りの場合
        // は従来どおり選び、最終ガードで無回答にする。
        let has_alternative = cands.iter().any(|(_, c)| {
            c.as_ref()
                .map(|b| !is_revived_detour(store, graph, from, to, b, Some(vc)))
                .unwrap_or(false)
        });
        let mut best: Option<FareBody> = None;
        for (label, cand) in cands {
            if has_alternative
                && cand
                    .as_ref()
                    .map(|b| is_revived_detour(store, graph, from, to, b, Some(vc)))
                    .unwrap_or(false)
            {
                continue;
            }
            trace_stage(label, cand.as_ref().map(|b| &b.fares), cand.as_ref().and_then(|b| b.distance_km));
            if let Some(cand) = cand {
                let better = match &best {
                    None => true,
                    Some(b) => {
                        fare_key_select(&cand.fares, cand.distance_km.unwrap_or(f64::INFINITY))
                            < fare_key_select(&b.fares, b.distance_km.unwrap_or(f64::INFINITY))
                    }
                };
                if better {
                    best = Some(cand);
                }
            }
        }
        best
    };

    // rescue_compare: 通常段に回答があっても救済段（banned再試行
    // kv_chain）の候補を生成し、通常段回答と fare_key_select で
    // 比較して選ぶ。救済候補が厳密に良い場合のみ置換する。
    // 再試行枠（相異なる採用6件・総12回）は kv_chain_run 内。published/flat/
    // gateway/leg の早期回答とは比較しない（通常段回答が対象）。
    let pick_with_rescue = |normal: Option<FareBody>,
                            try_kv_chain: &dyn Fn(bool) -> Option<FareBody>|
     -> Option<FareBody> {
        let normal = normal?;
        if !crate::flags::flags().rescue_compare
            || !crate::flags::flags().final_rescue
        {
            return Some(normal);
        }
        match try_kv_chain(true) {
            Some(rescue)
                if !is_revived_detour(store, graph, from, to, &rescue, Some(vc))
                    // 救済候補が通常段回答より主スロットで高い場合は、
                    // 深夜・休日枠の null 回避（slot_null_avoid の帯比較）
                    // を理由に置換しない（大高発型: 通常7,020円を救済
                    // 7,960円が帯内 null 数で押しのけた）。
                    && fare_key(&rescue.fares, 0.0).0 <= fare_key(&normal.fares, 0.0).0
                    && fare_key_select(
                    &rescue.fares,
                    rescue.distance_km.unwrap_or(f64::INFINITY),
                ) < fare_key_select(
                    &normal.fares,
                    normal.distance_km.unwrap_or(f64::INFINITY),
                ) =>
            {
                trace_stage("stage_rescue_compare", Some(&rescue.fares), rescue.distance_km);
                Some(rescue)
            }
            _ => Some(normal),
        }
    };

    // 3. グラフ計算 → 2.6 → 2.7 → 2.8
    if graph.is_some() {
        let _t = std::time::Instant::now();
        let leg = leg_fare(
            store,
            graph,
            from,
            to,
            vc,
            true,
            true,
            fallback,
            EndpointDir {
                entry_peer: Some(to),
                exit_peer: Some(from),
                etc_only,
            },
        );
        stats::add(0, _t.elapsed().as_nanos());
        if let Some(leg) = leg {
            // structural_violation は leg 候補段階で同一 fallback で
            // 検査済み（直接 OD leg の全返却経路）のため再検査しない。
            if let Some(normal) = leg.fares.normal.filter(|_| physical_ok(graph, &leg.path)) {
                // 救済候補（制限準拠最短路）は通常段（合成・チェーン）
                // の候補と比較してから採用する。救済候補は方向違反
                // 回避のために生成した次善経路であり、通常段に安い
                // 合法候補がある場合にそれを押しのけてはならない
                // （須美江→千葉東特大: 準拠候補1,752.8km/98,210円が
                // 合成候補1,429.7km/85,030円を押しのけた型）。
                if leg.rescue {
                    if let Some(body) = pick_with_rescue(
                        pick_normal_stages(&try_composition, &try_kv_chain),
                        &try_kv_chain,
                    ) {
                        if fare_key_select(
                            &body.fares,
                            body.distance_km.unwrap_or(f64::INFINITY),
                        ) < fare_key_select(&leg.fares, leg.dist)
                        {
                            trace_stage(
                                "stage_rescue_leg_compare",
                                Some(&body.fares),
                                body.distance_km,
                            );
                            return FareResult::Ok(body);
                        }
                    }
                }
                // P5大回り合成比較（detour_compare）: グラフ解が大回り
                // 発火条件を満たすとき同一成分ポータル合成を評価し、
                // 通常料金・距離とも厳密に小さく、端点方向が確定OK
                // （違反でも判定不能でもない）場合のみ採用する。
                if crate::flags::flags().detour_compare
                    && detour_compare_trigger(store, from, to, leg.dist)
                {
                    if let Some(comp) = compose_across_regions_cmp(
                        store,
                        graph,
                        from,
                        to,
                        vc,
                        true,
                        fallback,
                        Some((leg.dist, normal)),
                    ) {
                        // ETC専用端点ODでは通常枠が抑制されるため、
                        // 合成候補はETCも leg より安い場合のみ採用する
                        // （通常だけ安い大回り合成がETC値上げを残す型）。
                        let adopt = comp.fares.normal.map(|n| n < normal).unwrap_or(false)
                            && (!etc_only
                                || match (comp.fares.etc, leg.fares.etc) {
                                    (Some(c), Some(l)) => c < l,
                                    _ => false,
                                })
                            && comp.dist < leg.dist
                            && physical_ok(graph, &comp.path)
                            && comp_entry_ok(store, graph, from, to, &comp, vc)
                            && comp_exit_ok(store, graph, from, to, &comp, vc);
                        if std::env::var_os("RSFARE_DEBUG_DETOUR").is_some() {
                            eprintln!(
                                "detour_compare {from}->{to} comp dist={} normal={:?} etc={:?} entry={:?} exit={:?} phys={} path={:?}",
                                comp.dist,
                                comp.fares.normal,
                                comp.fares.etc,
                                entry_verdict(store, graph, from, &comp.path, Some(to), Some(vc)),
                                exit_verdict(store, graph, to, &comp.path, Some(from), Some(vc)),
                                physical_ok(graph, &comp.path),
                                comp.path
                            );
                            for l in &comp.legs { eprintln!("  leg {}->{} portal={} entry_sign={:?} exit_sign={:?} path={:?}", l.from, l.to, l.portal, l.entry_sign, l.exit_sign, l.leg.path); }
                        }
                        if adopt {
                            trace_stage(
                                "stage_detour_compare",
                                Some(&comp.fares),
                                Some(comp.dist),
                            );
                            return FareResult::Ok(comp_to_body(store, graph, comp, vc));
                        }
                    }
                }
                return FareResult::Ok(FareBody {
                    source: "computed",
                    distance_km: Some(leg.dist),
                    fares: leg.fares,
                    breakdown: breakdown_for_leg(
                        store,
                        graph,
                        from,
                        to,
                        normal,
                        leg.dist,
                        vc,
                        Some(&leg.steps),
                    ),
                    passed: leg
                        .path
                        .iter()
                        .map(|id| (id.clone(), node_name(store, graph, id)))
                        .collect(),
                });
            }
        }
        if let Some(body) = pick_with_rescue(
            pick_normal_stages(&try_composition, &try_kv_chain),
            &try_kv_chain,
        ) {
            return FareResult::Ok(body);
        }
        // 救済（banned再試行）は通常探索が全て無回答のときだけ
        // （rescue_compare 時は通常段回答との比較にも使う、上記）。
        if crate::flags::flags().final_rescue {
            if let Some(body) = try_kv_chain(true) {
                return FareResult::Ok(body);
            }
        }
        return FareResult::Err("no_route_in_graph".to_string());
    }
    if let Some(body) = pick_with_rescue(
        pick_normal_stages(&try_composition, &try_kv_chain),
        &try_kv_chain,
    ) {
        return FareResult::Ok(body);
    }
    if crate::flags::flags().final_rescue {
        if let Some(body) = try_kv_chain(true) {
            return FareResult::Ok(body);
        }
    }
    FareResult::Err("no_data".to_string())
}

pub fn get_fare(store: &Store, graph: Option<&Graph>, from: &str, to: &str, vc: VehicleClass) -> FareResult {
    get_fare_wrapper(store, graph, from, to, vc, 0)
}

/// 公開エントリ。端点チェック付き計算（get_fare_checked）の結果に
/// breakdown の不変条件を最終適用する（TS getFare と同一）:
///   - 同一 route_id 行の集約（leg 単位生成・迂回合成で割れた行の統合）
///   - 回答あり（自ペア除く）で breakdown が空なら両端から合成
///   - fare_share 合計を基準料金（normal、無ければ etc/midnight/holiday）
///     に一致させる
/// fares / distance_km / passed / source には一切触れない。
/// 迂回合成の leg もこの入口を通るため、各 leg で不変条件が成立した
/// 状態で合算される。
fn get_fare_wrapper(store: &Store, graph: Option<&Graph>, from: &str, to: &str, vc: VehicleClass, depth: usize) -> FareResult {
    let result = get_fare_checked(store, graph, from, to, vc, depth);
    let mut body = match result {
        FareResult::Ok(b) => b,
        err => return err,
    };
    if from == to {
        return FareResult::Ok(body);
    }
    let basis = body
        .fares
        .normal
        .or(body.fares.etc)
        .or(body.fares.midnight)
        .or(body.fares.holiday);
    let mut breakdown = aggregate_breakdown(std::mem::take(&mut body.breakdown));
    if breakdown.is_empty() {
        breakdown = breakdown_for_leg(
            store,
            graph,
            from,
            to,
            basis.unwrap_or(0.0),
            body.distance_km.unwrap_or_else(|| est_dist_km(store, from, to)),
            vc,
            None,
        );
    }
    body.breakdown = reconcile_breakdown(breakdown, basis);
    FareResult::Ok(body)
}

/// FIX9 端点チェック付き計算（departure=null、TS getFareChecked 相当）
/// 2026-12-20 TS同期: ord_group・経路パス方式の方向判定・exit_etc_dir
///
/// まず fallback=false で計算する。回答が得られればそれを返す。
/// 無回答で失敗理由が方向/経路系の場合、(from,to,vc) が
/// M:fallback_allow に載っているか、方向理由の失敗か、端点に
/// 方向制限がある場合に fallback=true（探索範囲拡大）で再試行
/// する（2026-12-27 方向判定修正。詳細は下記 direction_related）。
fn get_fare_checked(store: &Store, graph: Option<&Graph>, from: &str, to: &str, vc: VehicleClass, depth: usize) -> FareResult {
    let allowlisted = store
        .meta
        .fallback_allow
        .contains(&(from.to_string(), to.to_string(), vc.idx() as u8));
    let (result, retryable) = get_fare_checked_attempt(store, graph, from, to, vc, false, false);
    let (mut base, mut base_retryable) = match result {
        FareResult::Ok(_) => (result, false),
        FareResult::Err(reason) => {
            // 方向判定修正: fallback 再試行の範囲を allowlist
            // 掲載分だけでなく、方向理由で失敗した OD と端点に
            // 方向制限がある OD へ広げる。方向フィルタ付き探索
            // （次善候補）で正当回答を回復するため（C4件・
            // 正当16・旧クリーン27の実測に基づく）。方向制限の
            // 無い no_route 全件には広げない（計算量と大回り
            // 回答化の回避）。救済ゲートは従来どおり維持する。
            // dir_verdict OFF時は旧意味論で allowlist のみ再試行する。
            let direction_related = crate::flags::flags().dir_verdict
                && (reason.starts_with("entry_direction_not_allowed")
                || reason.starts_with("exit_direction_not_allowed")
                || endpoint_direction_restricted(store, graph, from, to));
            if retryable && (allowlisted || direction_related) {
                get_fare_checked_attempt(store, graph, from, to, vc, true, false)
            } else {
                (FareResult::Err(reason), retryable)
            }
        }
    };
    // 最終段救済（2026-12-27 方針）: banned 再試行は全段で
    // 無回答だったトップレベル OD だけに使う。既存回答（通常段・
    // fallback 段のいずれか）を置き換えることは構造上ない。
    // 部分区間（depth>0 の合成 leg 等）では使わない。
    // 範囲是正（2026-12-27 72f全OD不合格を受けて）: 救済で緩めるのは
    // 探索の打ち切り・枝刈りだけで、通行の制約は緩めない。失敗理由が
    // 方向制限（entry/exit_direction_not_allowed）の OD は救済しない
    // （72fでは方向理由941,344件を大回りで答えてしまった）。
    // 救済対象は経路系の失敗（no_route_in_graph / no_data）のみ。
    // さらに、端点に方向制限（entry_dir/exit_dir）がある OD は、
    // 理由が no_route でも救済しない。物理検査で方向違反候補が
    // 先に落ちると理由が no_route に化け、救済が許可方向から
    // 大回りで接近して答えてしまうため（代表・held-out サンプルで
    // 方向理由の新規回答70件がこの形で残った。2026-12-27 実測）。
    // 例外は peer 符号で許可方向と確定する同一路線 OD のみ。
    // 代償として、端点が半ICで候補枯渇した正当な救済
    // （例 AKITA-01→STN-033）も無回答に戻る。
    let direction_blocked = endpoint_direction_restricted(store, graph, from, to);
    let rescue_in_scope = !direction_blocked
        && matches!(
            &base,
            FareResult::Err(reason) if reason == "no_route_in_graph" || reason == "no_data"
        );
    if depth == 0
        && base_retryable
        && rescue_in_scope
        && crate::flags::flags().final_rescue
    {
        if let FareResult::Err(_) = base {
            let (rescue, _) =
                get_fare_checked_attempt(store, graph, from, to, vc, false, true);
            match rescue {
                FareResult::Ok(_) => {
                    base = rescue;
                    base_retryable = false;
                }
                FareResult::Err(_) if allowlisted => {
                    let (rescue2, _) =
                        get_fare_checked_attempt(store, graph, from, to, vc, true, true);
                    if let FareResult::Ok(_) = rescue2 {
                        base = rescue2;
                        base_retryable = false;
                    }
                }
                _ => {}
            }
        }
    }
    let _ = base_retryable;
    // no_answer_rescue（2026-12-31 山田24是正）: 全段無回答で
    // 端点に方向制限がある OD に限り、構造規則B（置換型）だけを
    // 迂回して再試行する。既存回答は変えない。採用条件:
    // 方向判定 Violation でない・物理検査OK・経路全体方向違反
    // なし（規則A/折り返し含む）・逆向き OD に回答があり距離が
    // 逆向きの1.5倍+10km以内・直線距離の2.5倍+30km以内。
    // 逆向き照合は置換型（公式が代替ICで答え半ICでは答えない）
    // の無条件復活を防ぐための条件で、山田型（逆向き77.0kmに
    // 対し76.6km）は満たす。
    if depth == 0
        && crate::flags::flags().no_answer_rescue
        && matches!(
            &base,
            FareResult::Err(reason) if reason == "no_route_in_graph" || reason == "no_data"
        )
        && endpoint_direction_restricted(store, graph, from, to)
    {
        set_subst_bypass(true);
        let (rescue, _) = get_fare_checked_attempt(store, graph, from, to, vc, true, false);
        set_subst_bypass(false);
        if std::env::var_os("RSFARE_DEBUG_RESCUE").is_some() {
            eprintln!("RESCUE {from}->{to} attempt={:?}", match &rescue { FareResult::Ok(b) => format!("ok dist={:?} fares={:?} path={:?}", b.distance_km, b.fares, b.passed.iter().map(|(i,_)| i.clone()).collect::<Vec<_>>()), FareResult::Err(r) => format!("err {r}") });
        }
        if let FareResult::Ok(body) = rescue {
            let path: Vec<String> = body.passed.iter().map(|(id, _)| id.clone()).collect();
            let dist = body.distance_km.unwrap_or(f64::INFINITY);
            let straight = straight_dist_km(store, from, to);
            let reverse = get_fare_checked(store, graph, to, from, vc, depth + 1);
            let reverse_ok = match &reverse {
                FareResult::Ok(rb) => rb
                    .distance_km
                    .map(|rd| dist <= rd * 1.5 + 10.0)
                    .unwrap_or(false),
                FareResult::Err(_) => false,
            };
            if std::env::var_os("RSFARE_DEBUG_RESCUE").is_some() {
                eprintln!("RESCUE {from}->{to} dist={dist} straight={straight} reverse_ok={reverse_ok} phys={} entry={:?} exit={:?} pdv={:?}", physical_ok(graph, &path), entry_verdict(store, graph, from, &path, Some(to), Some(vc)), exit_verdict(store, graph, to, &path, Some(from), Some(vc)), path_direction_violation(store, graph, from, to, &path, true, Some(vc)));
            }
            // 検証の経路全体検査でも規則Bだけは迂回したまま見る
            // （規則A・折り返し・端点方向は通常どおり）。
            set_subst_bypass(true);
            let pdv_ok =
                path_direction_violation(store, graph, from, to, &path, true, Some(vc)).is_none();
            set_subst_bypass(false);
            if reverse_ok
                && physical_ok(graph, &path)
                && entry_verdict(store, graph, from, &path, Some(to), Some(vc))
                    != DirVerdict::Violation
                && exit_verdict(store, graph, to, &path, Some(from), Some(vc))
                    != DirVerdict::Violation
                && pdv_ok
                && (straight <= 0.0 || dist <= straight * 2.5 + 30.0)
            {
                base = FareResult::Ok(body);
            }
        }
    }
    // no_answer_synth_rescue（2027-01-01 fix3無回答化回帰339件）:
    // 全段無回答の場合に限り、中継ノードXで2区間に分けた合成
    // （from→X、X→to の既存回答の連結）を試す。候補生成の
    // 予算・状態剪定で合法経路が落ちる型（大高restricted pair・
    // endpoint_portal_block・千葉ペア追加で旧候補が消えたOD）
    // への対処で、既存回答は変えない。採用条件は
    // no_answer_synth_rescue 内の全体検査（物理・方向・
    // endpoint blocked hops・距離上限）を参照。
    if depth == 0
        && crate::flags::flags().no_answer_rescue
        && matches!(
            &base,
            FareResult::Err(reason) if reason == "no_route_in_graph" || reason == "no_data"
        )
    {
        if let Some(body) = no_answer_synth_rescue(store, graph, from, to, vc) {
            base = FareResult::Ok(body);
        }
    }
    // detour_guard_revived: 弱スキャン連続限定で復活した候補
    // （revived_by_weakscan）に限り、回答距離が直線距離の2倍
    // 以上かつ差50km以上の大回りは無回答にする。基準は
    // guard_and_classify の検証値（新規32件中この基準該当は
    // 大回り4件のみ、比3.77倍以上）。一般候補に使うと既存合法
    // 回答が落ちる（D legal 71件該当）ため、適用範囲を復活
    // 候補に絞る。候補段階ではなく最終回答で落とすため、
    // 次善候補の探索はしない（無回答化）。
    if depth == 0 && crate::flags::flags().detour_guard_revived {
        if let FareResult::Ok(body) = &base {
            let straight = straight_dist_km(store, from, to);
            let dist = body.distance_km.unwrap_or(0.0);
            if straight > 0.0
                && dist >= straight * 2.0
                && dist - straight >= 50.0
                && revived_by_weakscan(
                    store,
                    graph,
                    from,
                    to,
                    &body
                        .passed
                        .iter()
                        .map(|(id, _)| id.clone())
                        .collect::<Vec<_>>(),
                    Some(vc),
                )
            {
                base = FareResult::Err("no_route_in_graph".to_string());
            }
        }
    }
    // C版: 国道7号合成候補（クロード案）。本線プールはBそのまま
    // （上の base）で、国道7号はグラフ辺にせず「発地→鶴岡IC＋
    // 国道7号3.9km/0円＋鶴岡西IC→着地」と逆方向の合成候補を
    // 別プールで作り、価格付け後の最小値を選ぶ。同額は非国道7号
    // （base）優先。base がある場合は基準スロットが厳密に安く、
    // 他スロットが上がらず null 化しない場合のみ採用する
    // （B→Cで値上げ・null化・無回答化を構造的に出さない）。
    // 合成の前後 leg は depth+1 で計算し、合成の再帰はしない
    // （国道7号使用は最大1回）。
    if depth == 0 && from != to && route7_synth_in_scope(store, from, to, &base) {
        if let Some(synth) = route7_synth_candidate(store, graph, from, to, vc) {
            let adopt = match &base {
                // 範囲是正（2026-12-26 全OD実測）: 合成距離が base
                // より長い「迂回して安くする」採用はしない（76,820件）。
                // 生存する値下げ56,350件はほぼ B 迂回の是正。
                FareResult::Ok(b) => {
                    synth_strictly_better(&b.fares, &synth.fares)
                        && matches!(
                            (b.distance_km, synth.distance_km),
                            (Some(bd), Some(sd)) if sd <= bd
                        )
                }
                // 新規回答は合成距離が直線距離の1.6倍以内の場合のみ
                // （est_dist_km は直線×1.3）。遠回り合成で無回答を
                // 埋めない。
                FareResult::Err(_) => {
                    (synth.fares.normal.is_some()
                        || synth.fares.etc.is_some()
                        || synth.fares.midnight.is_some()
                        || synth.fares.holiday.is_some())
                        && synth
                            .distance_km
                            .map(|sd| sd <= est_dist_km(store, from, to) / 1.3 * 1.6)
                            .unwrap_or(false)
                }
            };
            if adopt {
                return FareResult::Ok(synth);
            }
        }
    }
    base
}


/// 合成救済経路の1本価格付け（2027-01-02 料金の付け方修正）。
///
/// 従来は中継点Xで分けた2区間の既存回答料金を合算していたため、
/// Xが同一料金体系の途中でもターミナルチャージ（150円/回）が
/// 二重計上され、長距離逓減（100km超25%・200km超30%）が区間
/// ごとに判定されて喪失し、10円丸めも二重に掛かって、公式通し
/// 料金より高めに出る構造があった（official_check.md 6.1）。
///
/// 修正: 連結経路を1本として、会社別に価格付けする。ただし
/// 会社境界では分ける。首都高⇔NEXCOは協定上、料金距離が接続部
/// で区切られ固定額150円が首都高利用1回に課されるため、会社別
/// 計算・合算が公式の形（同6.2）。他の都市高速（阪神・名古屋・
/// 福岡・広島等）も料金体系が別であるため会社ごとに分ける。
/// NEXCO東/中/西相互間で逓減・ターミナルチャージが通算されるか
/// は公式明文未確認（不明）。既存の料金モデル（composed_route_fare
/// の算式プール、通常回答全般）はNEXCO3社を通算しており、合成
/// 経路だけ会社ごとに分けると通常回答と不整合になり、標本では
/// 値上げ（TOHOKU_CHUO-01→SAKAI_SENBOKU-05 +780円）も出たため、
/// 既定は既存モデルどおりNEXCO3社を通算し、不明であることは
/// 報告書で分けて扱う（分離計算は RSFARE_SYNTH_PRICING=
/// company_separate で測定可能）。同一会社へ再進入する場合は連続区間（ラン）ごと
/// に分ける（利用1回ごとの固定額という公式構造に合わせる）。
/// 国道7号ホップ（降りて乗り直し）は従来どおり料金区間の分割。
///
/// 経路の passed にはグラフ辺でない跳躍ホップ（都市高速ネット
/// ワーク内の leg、ポータル間の公表ペア leg 等）が含まれるため、
/// ランの価格付けはホップの型で分ける:
///   - グラフ辺ラン: 既存の料金モデル（composed_route_fare:
///     section atomの公表ペア・定額区間・算式プール。ターミナル
///     チャージと逓減と丸めはラン内で1回だけ）
///   - 同一会社内の跳躍ホップ: グラフ最短路で展開でき、展開先も
///     同一会社内に収まる場合は展開してグラフ辺ランに含める
///     （中継点Xやポータルで割れた同一会社区間を1本に戻す）。
///     展開できない跳躍はその区間だけ leg_fare（公表ペア等）で
///     価格付けする（この部分は会社内でも固定額が別に立つ部分
///     的な残存で、検証で件数を数える）
///   - ペア/定額ネットワーク内の跳躍ラン: ネットワーク全体を
///     leg_fare（公表ペア料金）で1回だけ価格付けする
///   - 会社を跨ぐ跳躍ホップ: leg_fare で価格付けする
/// ラン間は sum_split_fare_sets（割引枠のフォールバック規則
/// 込み）で合算する。価格付けできないランがある場合は None を
/// 返し、呼び出し側は従来の2区間合算へフォールバックする。
fn synth_path_fare(
    store: &Store,
    graph: Option<&Graph>,
    path: &[String],
    vc: VehicleClass,
) -> Option<FareSet> {
    let graph = graph?;
    if path.len() < 2 {
        return None;
    }
    // 測定用スイッチ: legsum（従来合算）/ company_separate
    // （NEXCO3社も分離）/ 既定は会社別・NEXCO3社通算
    let mode = std::env::var("RSFARE_SYNTH_PRICING").unwrap_or_default();
    if mode == "legsum" {
        return None;
    }
    let nexco_pool = mode != "company_separate";
    let company_key = |company: &str| -> String {
        if nexco_pool && company.starts_with("NEXCO_") {
            "NEXCO".to_string()
        } else {
            company.to_string()
        }
    };
    let node_company = |id: &str| -> String {
        let (_, route, company) = node_ref(store, Some(graph), id);
        if !company.is_empty() {
            company
        } else {
            company_for_route(store, &route, Some(id))
        }
    };
    let leg_span_fare = |a: &str, b: &str| -> Option<FareSet> {
        if a == b {
            return Some(FareSet {
                normal: Some(0.0),
                etc: Some(0.0),
                midnight: Some(0.0),
                holiday: Some(0.0),
            });
        }
        leg_fare(
            store,
            Some(graph),
            a,
            b,
            vc,
            false,
            false,
            false,
            EndpointDir {
                entry_peer: None,
                exit_peer: None,
                etc_only: false,
            },
        )
        .map(|leg| leg.fares)
    };
    let mut run_fares: Vec<FareSet> = Vec::new();
    let mut partial_spans = 0usize;
    for sub in split_path_at_route7(path) {
        if sub.len() < 2 {
            continue;
        }
        // ホップごとのランキー。0kmグラフ辺（同一施設リンク等）は
        // 会社境界を作らないよう前後の priced ホップへ寄せる。
        let mut keys: Vec<Option<String>> = Vec::with_capacity(sub.len() - 1);
        for w in sub.windows(2) {
            let (u, v) = (&w[0], &w[1]);
            // ポータル遷移（同一施設の双子ノード間）は0円・0kmで、
            // 料金区間の境界になる（compose の portal leg と同一）。
            let is_portal = store
                .statics
                .portal_adj
                .get(u)
                .map(|peers| peers.iter().any(|x| x == v))
                .unwrap_or(false);
            if is_portal {
                keys.push(Some("PORTAL".to_string()));
                continue;
            }
            let hops = graph.path_hops(&[u.clone(), v.clone()]);
            if let Some(hop) = hops.first() {
                let km: f64 = hop.segs.iter().map(|s| s.km).sum();
                if km <= 0.0 {
                    keys.push(None);
                    continue;
                }
                let company = company_for_route(store, &hop.route, Some(u));
                if company.is_empty() {
                    if std::env::var_os("RSFARE_DEBUG_RESCUE").is_some() {
                        eprintln!("SYNTHPRICE empty company route={} {u}->{v}", hop.route);
                    }
                    return None;
                }
                keys.push(Some(company_key(&company)));
                continue;
            }
            // 跳躍ホップ: region（G=グラフ成分 / F=定額ネット /
            // P=ペアネット、compose と同一規則）で分ける。
            let ru = store.statics.region_of.get(u).cloned();
            let rv = store.statics.region_of.get(v).cloned();
            if ru.is_some() && ru == rv {
                let region = ru.unwrap();
                if let Some(net) = region.strip_prefix("P:") {
                    keys.push(Some(format!("NET:{net}")));
                    continue;
                }
                if let Some(net) = region.strip_prefix("F:") {
                    keys.push(Some(format!("FLAT:{net}")));
                    continue;
                }
            }
            if let Some(net) = shared_network_id(store, u, v) {
                keys.push(Some(format!("NET:{net}")));
            } else {
                let (cu, cv) = (node_company(u), node_company(v));
                if !cu.is_empty() && cu == cv {
                    keys.push(Some(company_key(&cu)));
                } else {
                    keys.push(Some(format!("JUMP:{u}>{v}")));
                }
            }
        }
        let mut last: Option<String> = None;
        for k in keys.iter_mut() {
            if k.is_some() {
                last = k.clone();
            } else if last.is_some() {
                *k = last.clone();
            }
        }
        let first = keys.iter().find_map(|k| k.clone());
        for k in keys.iter_mut() {
            if k.is_none() {
                *k = first.clone();
            }
        }
        // 連続する同一キーのホップをランにまとめて価格付けする。
        let mut start = 0usize;
        for i in 1..=keys.len() {
            if i < keys.len() && keys[i] == keys[start] {
                continue;
            }
            let key = keys[start].clone().unwrap_or_default();
            let run_path = &sub[start..=i];
            if key == "PORTAL" {
                // ポータル遷移は0円（ラン境界としてだけ働く）
                start = i;
                continue;
            } else if let Some(net) = key.strip_prefix("FLAT:") {
                // 定額ネットワークはラン全体で定額1回
                let fixed = store.meta.fixed.as_ref()?;
                let flat = fixed.networks.get(net)?;
                run_fares.push(FareSet {
                    normal: flat.fares[vc.idx()],
                    etc: flat.fares[vc.idx()],
                    midnight: flat.fares_midnight[vc.idx()],
                    holiday: flat.fares_holiday[vc.idx()],
                });
            } else if key.starts_with("NET:") || key.starts_with("JUMP:") {
                // ペア/定額ネットワーク内のランは公表ペア料金で
                // 全体を1回だけ価格付けする。全体ペアが無い場合は
                // ホップごとのペア料金合算へ落とす（部分的残存）。
                let pair_fare = |a: &str, b: &str| -> Option<FareSet> {
                    if a == b {
                        return Some(FareSet {
                            normal: Some(0.0),
                            etc: Some(0.0),
                            midnight: Some(0.0),
                            holiday: Some(0.0),
                        });
                    }
                    store.pairs.get(a, b, vc).and_then(|pair| {
                        if pair.n.is_some() || pair.e.is_some() {
                            Some(FareSet {
                                normal: pair.n,
                                etc: pair.e,
                                midnight: pair.m,
                                holiday: pair.h,
                            })
                        } else {
                            None
                        }
                    })
                };
                let whole = pair_fare(&run_path[0], &run_path[run_path.len() - 1])
                    .or_else(|| leg_span_fare(&run_path[0], &run_path[run_path.len() - 1]));
                let span_fare = match whole {
                    Some(f) => Some(f),
                    None if run_path.len() > 2 => {
                        let mut parts: Vec<FareSet> = Vec::new();
                        let mut ok = true;
                        for w in run_path.windows(2) {
                            match pair_fare(&w[0], &w[1])
                                .or_else(|| leg_span_fare(&w[0], &w[1]))
                            {
                                Some(f) => parts.push(f),
                                None => {
                                    ok = false;
                                    break;
                                }
                            }
                        }
                        if ok {
                            partial_spans += 1;
                            Some(sum_split_fare_sets(&parts, vc))
                        } else {
                            None
                        }
                    }
                    None => None,
                };
                if std::env::var_os("RSFARE_DEBUG_RESCUE").is_some() {
                    eprintln!("SYNTHPRICE run key={key} {}->{} fare={span_fare:?}", run_path[0], run_path[run_path.len()-1]);
                }
                run_fares.push(span_fare?);
            } else {
                // 会社ラン: 跳躍ホップを同一会社内のグラフ最短路で
                // 展開し、展開できない跳躍でランを割る。
                let mut expanded: Vec<String> = vec![run_path[0].clone()];
                let mut spans: Vec<Vec<String>> = Vec::new();
                let mut jump_spans: Vec<(String, String)> = Vec::new();
                for w in run_path.windows(2) {
                    let (u, v) = (&w[0], &w[1]);
                    if !graph.path_hops(&[u.clone(), v.clone()]).is_empty() {
                        expanded.push(v.clone());
                        continue;
                    }
                    let expansion = graph.shortest_path(u, v).and_then(|(_, p)| {
                        let inner_ok = p[1..p.len() - 1]
                            .iter()
                            .all(|n| !sub.contains(n))
                            && !path_uses_route7(&p)
                            && graph.path_hops(&p).iter().all(|hop| {
                                let km: f64 = hop.segs.iter().map(|s| s.km).sum();
                                km <= 0.0
                                    || company_key(&company_for_route(
                                        store,
                                        &hop.route,
                                        Some(&hop.from),
                                    )) == key
                            });
                        if inner_ok {
                            Some(p)
                        } else {
                            None
                        }
                    });
                    match expansion {
                        Some(p) => expanded.extend_from_slice(&p[1..]),
                        None => {
                            spans.push(std::mem::replace(
                                &mut expanded,
                                vec![v.clone()],
                            ));
                            jump_spans.push((u.clone(), v.clone()));
                        }
                    }
                }
                spans.push(expanded);
                for (idx, span) in spans.iter().enumerate() {
                    if span.len() >= 2 {
                        let steps = graph.path_steps(span);
                        run_fares.push(composed_route_fare(store, graph, span, &steps, vc));
                    }
                    if let Some((a, b)) = jump_spans.get(idx) {
                        partial_spans += 1;
                        run_fares.push(leg_span_fare(a, b)?);
                    }
                }
            }
            start = i;
        }
    }
    if run_fares.is_empty() {
        return None;
    }
    if std::env::var_os("RSFARE_DEBUG_RESCUE").is_some() {
        eprintln!(
            "SYNTHPRICE {}->{} runs={} partial_spans={}",
            path[0],
            path[path.len() - 1],
            run_fares.len(),
            partial_spans
        );
    }
    Some(sum_split_fare_sets(&run_fares, vc))
}

/// 無回答時の中継合成救済（2027-01-01 fix3無回答化回帰339件）。
///
/// 原因の切り分け（代表例）: 合法代替経路は存在し、その部分区間
/// （例 伊勢湾岸道→NGN-017、NGN-017→知多、知多→遊佐菅里、
/// 遊佐菅里→遊佐比子、小牧→東大阪北、東大阪北→大東鶴見、
/// 三瀬→鶴岡西、鶴岡西→松尾横芝）はいずれも単独ODとして回答
/// できるのに、全体ODでは候補生成（compose/kv_chain の予算・
/// 単一状態剪定・banned再試行6回）で合法候補に届かず無回答に
/// なる。フラグ単独OFFでは endpoint_portal_block 以外で回復
/// せず、banned再試行を60回に広げても代表10件中3件しか回復
/// せず大回り候補（知多→遊佐比子989km）も出た。
///
/// 対処: 全段無回答の場合に限り、楕円（直線from-X + 直線X-to）
/// 上位20件と両端点近傍各16件の中継ノードXについて from→X / X→to の既存
/// 回答（depth+1、再帰救済なし）を連結し、全体経路を検査して
/// 最安を採用する。探索の打ち切りを緩めるだけで通行制約は
/// 緩めない。採用条件:
///   - 逆向きODに回答があるか、端点に方向制限があること
///     （無条件の無回答埋めを防ぐゲート）
///   - 距離が直線の2.5倍+30km以内、かつ逆向き回答がある場合は
///     逆向き距離の1.5倍+10km以内（既存 no_answer_rescue と同基準）
///   - 物理検査OK（再訪・即時Uターン・ns区間・restricted pairなし）
///   - 入口/出口方向が Violation でなく、経路全体方向違反なし
///     （規則A/B・折り返し含む）、endpoint blocked hops に触れない
/// 是正済み無回答（西湘→小田原西、小牧→堀の内/豊山北）は
/// 連結経路が端点再訪・blocked hops で落ちるため復活しない。
/// 合成救済の計算量対策（2027-01-02、標本裁定の条件案2〜5）。
///
/// - ゲート前倒し: `RSFARE_SYNTH_GATE_FILE`（1行1OD、
///   `from<TAB>to`）が指定されたら、対象外ODでは合成救済を
///   一切走らせない（逆向き照会もしない）。対象一覧は fix3
///   シャードから事前計算する（make_gate_targets.py）。
/// - 候補削減: `RSFARE_SYNTH_STAGE2_REVERSE_ONLY=on` で第2段
///   （楕円80・近傍各48）を逆向き回答があるODだけに限る。
///   既定OFF。常時有効にすると無回答化回帰の回復1件
///   （遊佐比子→常滑・軽、接続点NGN-059は宛先近傍45位で
///   第2段でしか届かない）を失うことを標本で確認したため、
///   全OD投入時に損失と計算量を比べて有効化を判断する。
/// - キャッシュ共有: 部分区間回答キャッシュを thread-local から
///   プロセス全体共有へ変えた。ワーカー間で from→X / X→to の
///   再計算を避ける（同一キーの同時計算は重複しうるが、
///   ロックを保持して計算しないためデッドロックしない）。
/// - 車種共通化: `RSFARE_SYNTH_CLASS_COMMON=on` で、合成救済の
///   中継点選択をOD単位で1回だけ行い、他車種は同じ中継点で
///   区間回答を取り直して料金だけ車種別に価格付けする。
///   既定OFF（車種ごとに探索する従来挙動）。無回答は共有せず、
///   共有中継点で組めない車種は通常探索へ戻る。中継点の最適性は
///   最初に計算した車種の料金で決まるため、車種間で最適中継点
///   が割れるODでは料金が従来と変わりうる（標本で測定する）。
/// - 時間上限: `RSFARE_SYNTH_TIMEOUT_MS`（>0）でOD単位の上限を
///   設け、超過したら無回答のままにして件数とODを記録する
///   （`RSFARE_SYNTH_TIMEOUT_LOG` に追記）。判定は候補ごとの
///   区切りで行うため、部分区間照会1件自体が上限を超えて
///   走ることは止められない。既定は上限なし。
/// 統計は synth_stats_summary() で fare-batch / precompute の
/// 終了時に stderr へ出す。
#[derive(Default)]
struct SynthStats {
    calls: std::sync::atomic::AtomicU64,
    gate_skipped: std::sync::atomic::AtomicU64,
    stage2_skipped_no_reverse: std::sync::atomic::AtomicU64,
    timeouts: std::sync::atomic::AtomicU64,
    cache_hits: std::sync::atomic::AtomicU64,
    cache_misses: std::sync::atomic::AtomicU64,
    common_hits: std::sync::atomic::AtomicU64,
    common_misses: std::sync::atomic::AtomicU64,
    elapsed_ms_total: std::sync::atomic::AtomicU64,
}

static SYNTH_STATS: SynthStats = SynthStats {
    calls: std::sync::atomic::AtomicU64::new(0),
    gate_skipped: std::sync::atomic::AtomicU64::new(0),
    stage2_skipped_no_reverse: std::sync::atomic::AtomicU64::new(0),
    timeouts: std::sync::atomic::AtomicU64::new(0),
    cache_hits: std::sync::atomic::AtomicU64::new(0),
    cache_misses: std::sync::atomic::AtomicU64::new(0),
    common_hits: std::sync::atomic::AtomicU64::new(0),
    common_misses: std::sync::atomic::AtomicU64::new(0),
    elapsed_ms_total: std::sync::atomic::AtomicU64::new(0),
};

fn synth_stat_add(counter: &std::sync::atomic::AtomicU64, delta: u64) {
    counter.fetch_add(delta, std::sync::atomic::Ordering::Relaxed);
}

pub fn synth_stats_summary() -> String {
    use std::sync::atomic::Ordering::Relaxed;
    format!(
        "synth_stats calls={} gate_skipped={} stage2_skipped_no_reverse={} timeouts={} cache_hits={} cache_misses={} common_hits={} common_misses={} elapsed_ms_total={}",
        SYNTH_STATS.calls.load(Relaxed),
        SYNTH_STATS.gate_skipped.load(Relaxed),
        SYNTH_STATS.stage2_skipped_no_reverse.load(Relaxed),
        SYNTH_STATS.timeouts.load(Relaxed),
        SYNTH_STATS.cache_hits.load(Relaxed),
        SYNTH_STATS.cache_misses.load(Relaxed),
        SYNTH_STATS.common_hits.load(Relaxed),
        SYNTH_STATS.common_misses.load(Relaxed),
        SYNTH_STATS.elapsed_ms_total.load(Relaxed),
    )
}

/// 合成救済オプションの要約（manifest記録・混線防止用）。
/// ゲートファイルは中身のハッシュではなく件数で表す。
pub fn synth_opts_summary() -> String {
    format!(
        "gate_od={},class_common={},stage2_reverse_only={},timeout_ms={}",
        synth_gate_set().map(|g| g.len()).unwrap_or(0),
        synth_class_common() as u8,
        synth_stage2_reverse_only() as u8,
        synth_timeout().map(|d| d.as_millis()).unwrap_or(0),
    )
}

fn synth_timeout() -> Option<std::time::Duration> {
    static TIMEOUT: std::sync::OnceLock<Option<std::time::Duration>> =
        std::sync::OnceLock::new();
    *TIMEOUT.get_or_init(|| {
        std::env::var("RSFARE_SYNTH_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .map(std::time::Duration::from_millis)
    })
}

fn synth_class_common() -> bool {
    static COMMON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *COMMON.get_or_init(|| {
        matches!(
            std::env::var("RSFARE_SYNTH_CLASS_COMMON")
                .unwrap_or_default()
                .to_ascii_lowercase()
                .as_str(),
            "on" | "1" | "true"
        )
    })
}

fn synth_stage2_reverse_only() -> bool {
    static ONLY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ONLY.get_or_init(|| {
        matches!(
            std::env::var("RSFARE_SYNTH_STAGE2_REVERSE_ONLY")
                .unwrap_or_default()
                .to_ascii_lowercase()
                .as_str(),
            "on" | "1" | "true"
        )
    })
}

fn synth_gate_set() -> Option<&'static HashSet<(String, String)>> {
    static GATE: std::sync::OnceLock<Option<HashSet<(String, String)>>> =
        std::sync::OnceLock::new();
    GATE.get_or_init(|| {
        let path = std::env::var("RSFARE_SYNTH_GATE_FILE").ok()?;
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| {
            panic!("RSFARE_SYNTH_GATE_FILE が読めない: {path}: {e}")
        });
        let mut set = HashSet::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut parts = line.split(|c| c == '\t' || c == ',' || c == ' ');
            if let (Some(from), Some(to)) = (parts.next(), parts.next()) {
                set.insert((from.to_string(), to.to_string()));
            }
        }
        eprintln!("synth gate file: {} OD ({path})", set.len());
        Some(set)
    })
    .as_ref()
}

fn synth_timeout_log(from: &str, to: &str, vc: VehicleClass, elapsed_ms: u128) {
    static LOG: std::sync::OnceLock<Option<std::sync::Mutex<std::fs::File>>> =
        std::sync::OnceLock::new();
    let log = LOG.get_or_init(|| {
        let path = std::env::var("RSFARE_SYNTH_TIMEOUT_LOG").ok()?;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map(std::sync::Mutex::new)
            .ok()
    });
    if let Some(file) = log {
        use std::io::Write;
        if let Ok(mut f) = file.lock() {
            let _ = writeln!(f, "{from}\t{to}\t{}\t{elapsed_ms}", vc.name());
        }
    }
}

/// 部分区間回答のキャッシュ（プロセス全体で共有）。
/// フラグはプロセス内で確定済みのためキーに含めない。
/// データ版とグラフIDで分ける。
fn synth_subcall(
    store: &Store,
    graph: Option<&Graph>,
    a: &str,
    b: &str,
    vc: VehicleClass,
) -> Option<FareBody> {
    type CacheMap = HashMap<
        (String, Option<u64>, String, String, u8),
        Option<FareBody>,
        crate::types::FxBuildHasher,
    >;
    static CACHE: std::sync::OnceLock<std::sync::RwLock<CacheMap>> =
        std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::RwLock::new(HashMap::default()));
    let key = (
        store.meta.data_version.clone(),
        graph.map(|g| g.graph_id()),
        a.to_string(),
        b.to_string(),
        vc as u8,
    );
    if let Ok(map) = cache.read() {
        if let Some(hit) = map.get(&key) {
            synth_stat_add(&SYNTH_STATS.cache_hits, 1);
            return hit.clone();
        }
    }
    synth_stat_add(&SYNTH_STATS.cache_misses, 1);
    let result = match get_fare_checked(store, graph, a, b, vc, 1) {
        FareResult::Ok(body) => Some(body),
        FareResult::Err(_) => None,
    };
    if let Ok(mut map) = cache.write() {
        if map.len() >= 200_000 {
            map.clear();
        }
        map.insert(key, result.clone());
    }
    result
}

/// 車種共通化で共有する中継点の選択結果。
#[derive(Clone)]
struct SynthChoice {
    x: String,
}

fn synth_common_cache()
-> &'static std::sync::RwLock<HashMap<(String, Option<u64>, String, String), Option<SynthChoice>, crate::types::FxBuildHasher>>
{
    static CACHE: std::sync::OnceLock<
        std::sync::RwLock<
            HashMap<
                (String, Option<u64>, String, String),
                Option<SynthChoice>,
                crate::types::FxBuildHasher,
            >,
        >,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::RwLock::new(HashMap::default()))
}

/// 中継点Xで連結した候補を1件組み立て、全体検査を通れば返す。
/// 料金は2区間合算ではなく連結経路を1本として会社別に
/// 価格付けする（synth_path_fare、2027-01-02 料金付け修正）。
/// スロットの有無は従来の合算結果に合わせる。
fn synth_candidate_body(
    store: &Store,
    graph: Option<&Graph>,
    from: &str,
    to: &str,
    x: &str,
    vc: VehicleClass,
    leg1: &FareBody,
    leg2: &FareBody,
    dist_cap: f64,
) -> Option<FareBody> {
    let d1 = leg1.distance_km.unwrap_or(f64::INFINITY);
    let dist = d1 + leg2.distance_km.unwrap_or(f64::INFINITY);
    if dist > dist_cap {
        return None;
    }
    let leg_sum = FareSet {
        normal: sum_nullable(leg1.fares.normal, leg2.fares.normal),
        etc: sum_nullable(leg1.fares.etc, leg2.fares.etc),
        midnight: sum_nullable(leg1.fares.midnight, leg2.fares.midnight),
        holiday: sum_nullable(leg1.fares.holiday, leg2.fares.holiday),
    };
    let mut path: Vec<String> = leg1.passed.iter().map(|(id, _)| id.clone()).collect();
    let leg2_path: Vec<String> = leg2.passed.iter().map(|(id, _)| id.clone()).collect();
    if leg2_path.first().map(|s| s.as_str()) == Some(x) {
        path.extend_from_slice(&leg2_path[1..]);
    } else {
        path.extend_from_slice(&leg2_path);
    }
    let fares = match synth_path_fare(store, graph, &path, vc) {
        Some(mut f)
            if (leg_sum.normal.is_none() || f.normal.is_some())
                && (leg_sum.etc.is_none() || f.etc.is_some())
                && (leg_sum.midnight.is_none() || f.midnight.is_some())
                && (leg_sum.holiday.is_none() || f.holiday.is_some()) =>
        {
            if leg_sum.normal.is_none() {
                f.normal = None;
            }
            if leg_sum.etc.is_none() {
                f.etc = None;
            }
            if leg_sum.midnight.is_none() {
                f.midnight = None;
            }
            if leg_sum.holiday.is_none() {
                f.holiday = None;
            }
            f
        }
        _ => leg_sum,
    };
    if fares.normal.is_none() && fares.etc.is_none() {
        return None;
    }
    if path.first().map(|s| s.as_str()) != Some(from)
        || path.last().map(|s| s.as_str()) != Some(to)
        || !physical_ok(graph, &path)
        || endpoint_hops_blocked(store, from, &path, true)
        || endpoint_hops_blocked(store, to, &path, false)
        || entry_verdict(store, graph, from, &path, Some(to), Some(vc))
            == DirVerdict::Violation
        || exit_verdict(store, graph, to, &path, Some(from), Some(vc))
            == DirVerdict::Violation
        || path_direction_violation(store, graph, from, to, &path, true, Some(vc)).is_some()
    {
        return None;
    }
    if std::env::var_os("RSFARE_DEBUG_RESCUE").is_some() {
        eprintln!(
            "SYNTH {from}->{to} via {x} dist={dist} fares={fares:?} legsum={leg_sum:?} path={path:?}"
        );
    }
    let mut breakdown = leg1.breakdown.clone();
    breakdown.extend(leg2.breakdown.iter().cloned());
    Some(FareBody {
        source: "computed",
        distance_km: Some(js_round(dist * 10.0) / 10.0),
        fares,
        breakdown,
        passed: path
            .iter()
            .map(|id| (id.clone(), node_name(store, graph, id)))
            .collect(),
    })
}

/// 車種共通化: 共有された中継点で、この車種の区間回答を取り直して
/// 料金だけ車種別に組み立てる。ゲートと距離上限は車種ごとに
/// 再判定する（逆向き照会は共有キャッシュ経由で安い）。
fn synth_body_from_choice(
    store: &Store,
    graph: Option<&Graph>,
    from: &str,
    to: &str,
    vc: VehicleClass,
    choice: &SynthChoice,
) -> Option<FareBody> {
    let reverse_dist = synth_subcall(store, graph, to, from, vc).and_then(|b| b.distance_km);
    if reverse_dist.is_none() && !endpoint_direction_restricted(store, graph, from, to) {
        return None;
    }
    let straight = straight_dist_km(store, from, to);
    let mut dist_cap = if straight > 0.0 {
        straight * 2.5 + 30.0
    } else {
        f64::INFINITY
    };
    if let Some(rd) = reverse_dist {
        dist_cap = dist_cap.min(rd * 1.5 + 10.0);
    }
    let leg1 = synth_subcall(store, graph, from, &choice.x, vc)?;
    if leg1.distance_km.unwrap_or(f64::INFINITY) > dist_cap {
        return None;
    }
    let leg2 = synth_subcall(store, graph, &choice.x, to, vc)?;
    synth_candidate_body(store, graph, from, to, &choice.x, vc, &leg1, &leg2, dist_cap)
}

fn no_answer_synth_rescue(
    store: &Store,
    graph: Option<&Graph>,
    from: &str,
    to: &str,
    vc: VehicleClass,
) -> Option<FareBody> {
    let t0 = std::time::Instant::now();
    synth_stat_add(&SYNTH_STATS.calls, 1);
    // ゲート前倒し: 対象一覧があれば対象外では一切走らせない。
    if let Some(gate) = synth_gate_set() {
        if !gate.contains(&(from.to_string(), to.to_string())) {
            synth_stat_add(&SYNTH_STATS.gate_skipped, 1);
            synth_stat_add(
                &SYNTH_STATS.elapsed_ms_total,
                t0.elapsed().as_millis() as u64,
            );
            return None;
        }
    }
    let common_key = (
        store.meta.data_version.clone(),
        graph.map(|g| g.graph_id()),
        from.to_string(),
        to.to_string(),
    );
    if synth_class_common() {
        let cached = synth_common_cache()
            .read()
            .ok()
            .and_then(|map| map.get(&common_key).cloned());
        // 無回答（None）は共有しない。車種で区間回答の有無が割れる
        // ため、最初に計算した車種の無回答を他車種へ伝播させると
        // 回答を失う（標本で21件確認）。共有するのは採用中継点のみ。
        if let Some(Some(choice)) = cached {
            if let Some(body) = synth_body_from_choice(store, graph, from, to, vc, &choice) {
                synth_stat_add(&SYNTH_STATS.common_hits, 1);
                synth_stat_add(
                    &SYNTH_STATS.elapsed_ms_total,
                    t0.elapsed().as_millis() as u64,
                );
                return Some(body);
            }
            // 共有中継点でこの車種の回答が組めない場合は通常探索へ戻る。
        }
        synth_stat_add(&SYNTH_STATS.common_misses, 1);
    }
    let (result, choice, timed_out) = synth_search(store, graph, from, to, vc, t0);
    if synth_class_common() && !timed_out && choice.is_some() {
        if let Ok(mut map) = synth_common_cache().write() {
            if map.len() >= 200_000 {
                map.clear();
            }
            map.insert(common_key, choice);
        }
    }
    synth_stat_add(
        &SYNTH_STATS.elapsed_ms_total,
        t0.elapsed().as_millis() as u64,
    );
    result
}

/// 中継候補の探索本体。戻り値は (回答, 採用中継点, 時間超過か)。
fn synth_search(
    store: &Store,
    graph: Option<&Graph>,
    from: &str,
    to: &str,
    vc: VehicleClass,
    t0: std::time::Instant,
) -> (Option<FareBody>, Option<SynthChoice>, bool) {
    let deadline = synth_timeout().map(|d| t0 + d);
    let timed_out = |deadline: Option<std::time::Instant>| -> bool {
        deadline.map(|d| std::time::Instant::now() >= d).unwrap_or(false)
    };
    let reverse_dist = synth_subcall(store, graph, to, from, vc).and_then(|b| b.distance_km);
    if reverse_dist.is_none() && !endpoint_direction_restricted(store, graph, from, to) {
        return (None, None, false);
    }
    let straight = straight_dist_km(store, from, to);
    let mut dist_cap = if straight > 0.0 {
        straight * 2.5 + 30.0
    } else {
        f64::INFINITY
    };
    if let Some(rd) = reverse_dist {
        dist_cap = dist_cap.min(rd * 1.5 + 10.0);
    }
    // 中継候補: 楕円上位だけでなく端点近傍も入れる。合法経路の
    // 接続点（知多→遊佐比子の遊佐菅里、三瀬→千葉の鶴岡西等）は
    // 宛先/起点のすぐ近くにあり、楕円順位だけでは上位48件に
    // 入らない（直線沿いのノードで埋まる）ため。
    let mut scored: Vec<(f64, f64, f64, String)> = store
        .meta
        .nodes
        .iter()
        .map(|n| n.id.clone())
        .filter(|x| x != from && x != to)
        .filter_map(|x| {
            let d_from = straight_dist_km(store, from, &x);
            let d_to = straight_dist_km(store, &x, to);
            let ellipse = d_from + d_to;
            if straight > 0.0 && ellipse > straight * 1.8 + 40.0 {
                None
            } else {
                Some((ellipse, d_from, d_to, x))
            }
        })
        .collect();
    // 第1段（楕円20・近傍各16）で候補が見つからなければ第2段
    // （楕円80・近傍各48、試行済み除外）まで広げる。合法接続点が
    // 順位で落ちる型があるため（東海→大府東海/東浦知多/半田中央
    // と遊佐比子→常滑の接続点NGN-059呼続は楕円23位・近傍18〜45位
    // で第1段に入らず、409件中13件が未回復だった）。
    // 候補削減（2027-01-02）: RSFARE_SYNTH_STAGE2_REVERSE_ONLY=on
    // の場合のみ、第2段は逆向き回答があるODだけに限る。
    let mut best: Option<FareBody> = None;
    let mut best_x: Option<String> = None;
    let mut tried: Vec<String> = Vec::new();
    for (stage, (ellipse_take, near_take)) in [(20usize, 16usize), (80, 48)].iter().enumerate() {
        if stage == 1 && reverse_dist.is_none() && synth_stage2_reverse_only() {
            synth_stat_add(&SYNTH_STATS.stage2_skipped_no_reverse, 1);
            break;
        }
        let mut xs: Vec<(f64, String)> = Vec::new();
        for key_idx in 0..3 {
            scored.sort_by(|a, b| {
                let (ka, kb) = match key_idx {
                    0 => (a.0, b.0),
                    1 => (a.1, b.1),
                    _ => (a.2, b.2),
                };
                ka.partial_cmp(&kb)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.3.cmp(&b.3))
            });
            for (ellipse, _, _, x) in scored
                .iter()
                .take(if key_idx == 0 { *ellipse_take } else { *near_take })
            {
                if !xs.iter().any(|(_, y)| y == x) && !tried.iter().any(|y| y == x) {
                    xs.push((*ellipse, x.clone()));
                }
            }
        }
        xs.sort_by(|a, b| {
            a.0.partial_cmp(&b.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.1.cmp(&b.1))
        });
        for (_, x) in xs {
            if timed_out(deadline) {
                synth_stat_add(&SYNTH_STATS.timeouts, 1);
                synth_timeout_log(from, to, vc, t0.elapsed().as_millis());
                return (None, None, true);
            }
            tried.push(x.clone());
            let leg1 = match synth_subcall(store, graph, from, &x, vc) {
                Some(b) => b,
                None => continue,
            };
            if leg1.distance_km.unwrap_or(f64::INFINITY) > dist_cap {
                continue;
            }
            // 1本価格付けでは候補料金が第一区間料金単独より安くなる
            // 場合があり得る（ターミナルチャージ・逓減が1回分になる
            // ため）ので、第一区間料金による枝刈りはしない。
            if timed_out(deadline) {
                synth_stat_add(&SYNTH_STATS.timeouts, 1);
                synth_timeout_log(from, to, vc, t0.elapsed().as_millis());
                return (None, None, true);
            }
            let leg2 = match synth_subcall(store, graph, &x, to, vc) {
                Some(b) => b,
                None => continue,
            };
            let cand = match synth_candidate_body(
                store, graph, from, to, &x, vc, &leg1, &leg2, dist_cap,
            ) {
                Some(c) => c,
                None => continue,
            };
            let better = match &best {
                None => true,
                Some(b) => {
                    fare_key_select(&cand.fares, cand.distance_km.unwrap_or(f64::INFINITY))
                        < fare_key_select(&b.fares, b.distance_km.unwrap_or(f64::INFINITY))
                }
            };
            if better {
                best = Some(cand);
                best_x = Some(x);
            }
        }
        if best.is_some() {
            break;
        }
    }
    let choice = best_x.map(|x| SynthChoice { x });
    (best, choice, false)
}

/// 国道7号合成の適用範囲。base 経路が鶴岡回廊（庄内あさひ・鶴岡・
/// 鶴岡JCT・庄内空港・鶴岡西・三瀬）を通る場合のみ。base が
/// 無回答の場合は、理由が no_route_in_graph で、かつ端点のどちらか
/// が鶴岡から直線50km以内の場合のみ合成を計算する。
/// 範囲是正（2026-12-26 全OD実測）: 当初の「無回答で端点500km以内」
/// は、方向制限で無回答のODを逆方向入口＋鶴岡経由の大回りで
/// 答える新規回答401,674件を量産した（方向制限は無回答、という
/// ユーザー決定に反する）。方向制限理由では合成しない。
/// 範囲外は base のまま（B→Cの単調性は保たれる）。
fn route7_synth_in_scope(store: &Store, from: &str, to: &str, base: &FareResult) -> bool {
    const CORRIDOR: [&str; 6] = [
        "YAMAGATA-11",
        "YAMAGATA-12",
        "NITTOKU-01",
        "NITTOKU-02",
        "SUPP-FREE19-057",
        "SUPP-FREE19-056",
    ];
    match base {
        FareResult::Ok(b) => b
            .passed
            .iter()
            .any(|(id, _)| CORRIDOR.contains(&id.as_str())),
        FareResult::Err(reason) => {
            // est_dist_km は直線×1.3。50km直線 ≒ 65km換算。
            reason == "no_route_in_graph"
                && (est_dist_km(store, from, "YAMAGATA-12") <= 65.0
                    || est_dist_km(store, to, "YAMAGATA-12") <= 65.0)
        }
    }
}

/// 合成候補が base より採用に値するか: base の基準スロット
/// （優先順の最初の非null。ETC優先時 etc→normal→midnight→holiday、
/// 通常優先時 normal→etc→midnight→holiday）が厳密に安く、base に
/// ある全スロットが合成にもあり値上がりしないこと。全スロット
/// 非悪化の条件は B→C で値上げ・null化を構造的に出さないための
/// もので、どちらの基準でも維持する。
fn synth_strictly_better(base: &FareSet, synth: &FareSet) -> bool {
    let (b, s) = if etc_priority() {
        (
            [base.etc, base.normal, base.midnight, base.holiday],
            [synth.etc, synth.normal, synth.midnight, synth.holiday],
        )
    } else {
        (
            [base.normal, base.etc, base.midnight, base.holiday],
            [synth.normal, synth.etc, synth.midnight, synth.holiday],
        )
    };
    let basis = match b.iter().position(|v| v.is_some()) {
        Some(i) => i,
        None => return false,
    };
    match s[basis] {
        Some(sv) if sv < b[basis].unwrap() => {}
        _ => return false,
    }
    for i in 0..4 {
        if let Some(bv) = b[i] {
            match s[i] {
                Some(sv) if sv <= bv => {}
                _ => return false,
            }
        }
    }
    true
}

/// 合成 leg（depth+1 の get_fare_checked）。起点・終点が鶴岡IC/
/// 鶴岡西ICに固定されるため、スレッドローカルにキャッシュする
/// （事前計算では dest 側 leg が origin 間で再利用される）。
fn route7_synth_leg(
    store: &Store,
    graph: Option<&Graph>,
    a: &str,
    b: &str,
    vc: VehicleClass,
) -> Option<FareBody> {
    if a == b {
        return Some(FareBody {
            source: "computed",
            distance_km: Some(0.0),
            fares: FareSet {
                normal: Some(0.0),
                etc: Some(0.0),
                midnight: Some(0.0),
                holiday: Some(0.0),
            },
            breakdown: Vec::new(),
            passed: vec![(a.to_string(), node_name(store, graph, a))],
        });
    }
    use std::cell::RefCell;
    thread_local! {
        // graph_id は岩国辺を除いた変種グラフとの混線防止。
        static SYNTH_LEG_CACHE: RefCell<HashMap<(Option<u64>, String, String, String, u8), Option<FareBody>, crate::types::FxBuildHasher>> =
            RefCell::new(HashMap::default());
    }
    let key = (
        graph.map(|g| g.graph_id()),
        store.meta.data_version.clone(),
        a.to_string(),
        b.to_string(),
        vc as u8,
    );
    if let Some(hit) = SYNTH_LEG_CACHE.with(|c| c.borrow().get(&key).cloned()) {
        return hit;
    }
    let result = match get_fare_checked(store, graph, a, b, vc, 1) {
        FareResult::Ok(body) => Some(body),
        FareResult::Err(_) => None,
    };
    SYNTH_LEG_CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        if cache.len() >= 100_000 {
            cache.clear();
        }
        cache.insert(key, result.clone());
    });
    result
}

/// 岩国辺を除いた変種グラフ（スレッドローカルに1つ保持）。
/// 合成 leg の岩国上限で代替 leg を再計算するために使う。
/// 代理コスト重みは辺順が変わるため変種グラフ用に登録し直す。
/// statics（gateway/portal 等）は通常グラフ由来のまま使う。
fn iwakuni_banned_graph(store: &Store, graph: &Graph) -> Option<std::rc::Rc<Graph>> {
    use std::cell::RefCell;
    thread_local! {
        static IWAKUNI_BANNED_GRAPH: RefCell<Option<(String, u64, std::rc::Rc<Graph>)>> =
            const { RefCell::new(None) };
    }
    IWAKUNI_BANNED_GRAPH.with(|c| {
        if let Some((version, gid, hit)) = c.borrow().as_ref() {
            if *version == store.meta.data_version && *gid == graph.graph_id() {
                return Some(hit.clone());
            }
        }
        let data = store.meta.graph_data.as_ref()?;
        let banned = graph.iwakuni_banned_edges();
        let mut filtered = data.clone();
        filtered.edges.retain(|e| {
            !banned.contains(&format!("{}\0{}", e.a, e.b))
                && !banned.contains(&format!("{}\0{}", e.b, e.a))
        });
        let variant = std::rc::Rc::new(Graph::new(&filtered));
        register_proxy_weights(&variant);
        *c.borrow_mut() = Some((
            store.meta.data_version.clone(),
            graph.graph_id(),
            variant.clone(),
        ));
        Some(variant)
    })
}

/// 国道7号合成 leg への岩国上限。
///
/// 公式の複数経路特例（leg_fare_uncached の岩国上限）は直接 OD leg
/// にしか掛からず、合成候補は前後 leg の合算で価格付けされるため
/// 上限が漏れる。実際 C版範囲是正72d の岩国ban判定では新規超過
/// 82件が全件 route7_synth だった（2026-12-26）。
///
/// 代替価格の付け方: 当初案の「岩国辺禁止の制限準拠最短路を
/// composed_route_fare で価格付け」は82件に効かなかった。端点が
/// グラフ外ノード（JOBAN-22、DEJIMA-01 等、50/82件）では最短路が
/// 引けず、両端グラフ内でも composed 価格は公表ペア/KV連鎖で
/// 価格付けされた leg 料金より高く上限にならないためである。
/// そこで leg 自体を岩国辺を除いた変種グラフで再計算し（公表
/// ペアは禁止しない。ban判定と同一条件）、スロットごとに安い方
/// で上限する。表示経路・距離は合成 leg のまま。代替 leg が
/// 無回答なら上限しない。
///
/// 重なり判定は passed の隣接ホップが岩国辺そのものを使う場合と、
/// steps の overlaps_iwakuni の和集合。国道7号ホップは leg 内に
/// 無く、leg 内部の非隣接ホップ（KV連鎖の跳躍等）は path_steps が
/// 飛ばすが、岩国区間を跨ぐ跳躍は隣接ホップとして岩国辺
/// （五日市―岩国等の弦辺）で現れるため捕捉できる。
/// breakdown の fare_share は get_fare_wrapper の reconcile が
/// 上限適用後の基準料金へ比例再配分するため、ここでは触らない。
fn apply_iwakuni_cap_synth_leg(
    store: &Store,
    graph: Option<&Graph>,
    a: &str,
    b: &str,
    vc: VehicleClass,
    leg: &mut FareBody,
) {
    let graph = match graph {
        Some(g) => g,
        None => return,
    };
    // 変種グラフ上での再計算から再帰しない（通常グラフのときだけ）。
    if store.graph.as_ref().map(|g| g.graph_id()) != Some(graph.graph_id()) {
        return;
    }
    if a == b {
        return;
    }
    // 岩国区間の施設名が passed に無い leg は重なり得ない（早期終了。
    // 合成候補のたびに steps を作らないため）。
    const IWAKUNI_FACILITIES: [&str; 8] = [
        "五日市",
        "宮島スマート",
        "廿日市",
        "廿日市JCT",
        "大野",
        "大竹",
        "大竹JCT",
        "岩国",
    ];
    if !leg
        .passed
        .iter()
        .any(|(_, name)| IWAKUNI_FACILITIES.contains(&name.as_str()))
    {
        return;
    }
    let ids: Vec<String> = leg.passed.iter().map(|(id, _)| id.clone()).collect();
    if !graph.path_uses_iwakuni_banned_edge(&ids)
        && !overlaps_iwakuni(&graph.path_steps(&ids))
    {
        return;
    }
    // 代替 leg 料金は (data_version, a, b, vc) の決定的関数。
    // leg 端点の一方は鶴岡IC/鶴岡西ICに固定されるため、事前計算
    // では origin/dest 間で再利用される。
    use std::cell::RefCell;
    thread_local! {
        static IWAKUNI_CAP_LEG_CACHE: RefCell<HashMap<(String, String, String, u8), Option<FareSet>, crate::types::FxBuildHasher>> =
            RefCell::new(HashMap::default());
    }
    let key = (
        store.meta.data_version.clone(),
        a.to_string(),
        b.to_string(),
        vc as u8,
    );
    let cap = match IWAKUNI_CAP_LEG_CACHE.with(|c| c.borrow().get(&key).cloned()) {
        Some(hit) => hit,
        None => {
            let cap = iwakuni_banned_graph(store, graph).and_then(|variant| {
                match get_fare_checked(store, Some(&variant), a, b, vc, 1) {
                    FareResult::Ok(body) => Some(body.fares),
                    FareResult::Err(_) => None,
                }
            });
            IWAKUNI_CAP_LEG_CACHE.with(|c| {
                let mut cache = c.borrow_mut();
                if cache.len() >= 100_000 {
                    cache.clear();
                }
                cache.insert(key, cap);
            });
            cap
        }
    };
    let cap = match cap {
        Some(c) => c,
        None => return,
    };
    for (cur, cap_v) in [
        (&mut leg.fares.normal, cap.normal),
        (&mut leg.fares.etc, cap.etc),
        (&mut leg.fares.midnight, cap.midnight),
        (&mut leg.fares.holiday, cap.holiday),
    ] {
        if let (Some(c), Some(cap_v)) = (*cur, cap_v) {
            if cap_v < c {
                *cur = Some(cap_v);
            }
        }
    }
}

/// 国道7号合成候補を両方向作り、安い方を返す（同額は
/// 鶴岡IC→鶴岡西IC方向を優先）。前後 leg の通過ノードが重なる
/// 合成（同じ区間の再走行）は棄却する。外側 OD の端点方向判定と
/// ETC 専用端点の通常料金抑制は get_fare_checked_attempt と
/// 同じ規則を合成経路へ適用する。
fn route7_synth_candidate(
    store: &Store,
    graph: Option<&Graph>,
    from: &str,
    to: &str,
    vc: VehicleClass,
) -> Option<FareBody> {
    let (x, y) = ROUTE7_SPLIT_NODES;
    let mut best: Option<FareBody> = None;
    for (entry, exit) in [(x, y), (y, x)] {
        let mut leg1 = match route7_synth_leg(store, graph, from, entry, vc) {
            Some(l) => l,
            None => continue,
        };
        let mut leg2 = match route7_synth_leg(store, graph, exit, to, vc) {
            Some(l) => l,
            None => continue,
        };
        let ids1: HashSet<&str> = leg1.passed.iter().map(|(id, _)| id.as_str()).collect();
        if leg2.passed.iter().any(|(id, _)| ids1.contains(id.as_str())) {
            continue;
        }
        // leg 内部の重複ノード・即時Uターンを合成へ持ち込まない
        // （2026-12-26 全OD実測で新規物理違反674件の原因）。
        let combined: Vec<&str> = leg1
            .passed
            .iter()
            .chain(leg2.passed.iter())
            .map(|(id, _)| id.as_str())
            .collect();
        let mut seen: HashSet<&str> = HashSet::new();
        if combined.iter().any(|id| !seen.insert(id))
            || combined.windows(3).any(|w| w[0] == w[2])
            || graph
                .map(|g| {
                    combined
                        .windows(2)
                        .any(|w| g.is_ns_edge(w[0], w[1]))
                })
                .unwrap_or(false)
        {
            continue;
        }
        // 岩国上限は合算・採用判定・方向選択の前に leg 単位で適用し、
        // 価格付け後の最小値選択に上限後の料金を使う。
        apply_iwakuni_cap_synth_leg(store, graph, from, entry, vc, &mut leg1);
        apply_iwakuni_cap_synth_leg(store, graph, exit, to, vc, &mut leg2);
        let fares = sum_split_fare_sets(&[leg1.fares, leg2.fares], vc);
        let dist = leg1.distance_km.unwrap_or_else(|| est_dist_km(store, from, entry))
            + 3.9
            + leg2.distance_km.unwrap_or_else(|| est_dist_km(store, exit, to));
        let mut breakdown = leg1.breakdown.clone();
        breakdown.push(breakdown_row(store, "ROUTE7", 3.9, 0.0, Some(entry)));
        breakdown.extend(leg2.breakdown.iter().cloned());
        let mut passed = leg1.passed.clone();
        passed.extend(leg2.passed.iter().cloned());
        let body = FareBody {
            source: "computed",
            distance_km: Some(js_round(dist * 10.0) / 10.0),
            fares,
            breakdown,
            passed,
        };
        let body = match route7_synth_endpoint_check(store, graph, from, to, body) {
            Some(b) => b,
            None => continue,
        };
        // 方向選択（鶴岡→鶴岡西 / 逆）。ETC優先時は辞書式キー
        // （ETC→通常→距離）で全スロット null の候補は対象外、
        // 通常優先時（旧意味論）は最初の非nullスロット
        // （通常→ETC→深夜→休日）の安い方。
        let better = if etc_priority() {
            let has_fare = body.fares.etc.is_some()
                || body.fares.normal.is_some()
                || body.fares.midnight.is_some()
                || body.fares.holiday.is_some();
            let key = fare_key(&body.fares, body.distance_km.unwrap_or(f64::INFINITY));
            has_fare
                && match &best {
                    None => true,
                    Some(b) => key < fare_key(&b.fares, b.distance_km.unwrap_or(f64::INFINITY)),
                }
        } else {
            let key = |f: &FareSet| f.normal.or(f.etc).or(f.midnight).or(f.holiday);
            match (&best, key(&body.fares)) {
                (None, Some(_)) => true,
                (Some(b), Some(k)) => key(&b.fares).map(|bk| k < bk).unwrap_or(false),
                _ => false,
            }
        };
        if better {
            best = Some(body);
        }
    }
    best
}

/// 合成経路への外側 OD 端点方向判定＋ETC 専用端点抑制
/// （get_fare_checked_attempt の事後判定と同一規則）。
fn route7_synth_endpoint_check(
    store: &Store,
    _graph: Option<&Graph>,
    from: &str,
    to: &str,
    mut body: FareBody,
) -> Option<FareBody> {
    let meta_of = |id: &str| {
        store
            .meta
            .node_by_id
            .get(id)
            .map(|&i| &store.meta.nodes[i])
    };
    let from_meta = meta_of(from);
    let to_meta = meta_of(to);
    fn ord_sign(a: Option<&NodeMeta>, b: Option<&NodeMeta>) -> Option<i64> {
        let (a, b) = (a?, b?);
        if a.route.is_empty()
            || a.route != b.route
            || a.ord_group.as_deref().unwrap_or("") != b.ord_group.as_deref().unwrap_or("")
        {
            return None;
        }
        let d = b.ord? - a.ord?;
        Some(if d > 0.0 {
            1
        } else if d < 0.0 {
            -1
        } else {
            0
        })
    }
    let peer_sign = ord_sign(from_meta, to_meta);
    let mut entry_sign = peer_sign;
    let mut exit_sign = peer_sign;
    if entry_sign.is_none() || exit_sign.is_none() {
        let passed: Vec<Option<&NodeMeta>> =
            body.passed.iter().map(|(id, _)| meta_of(id)).collect();
        // 弱い証拠の補完も端点から同路線・同groupが連続する間だけ
        // （entry/exit_verdict と同一原則。ループ接近を再進入符号で
        // 誤判定しない）。
        if entry_sign.is_none() {
            for n in passed.iter().skip(1) {
                match ord_sign(from_meta, *n) {
                    Some(sign) if sign != 0 => {
                        entry_sign = Some(sign);
                        break;
                    }
                    Some(_) => continue,
                    None => {
                        // 同路線・同groupで符号未確定（同ord双子・
                        // ord欠落）は連続を切らない。それ以外は打ち切り。
                        let same = matches!((from_meta, *n), (Some(a), Some(b))
                            if !a.route.is_empty() && a.route == b.route
                                && a.ord_group.as_deref().unwrap_or("")
                                    == b.ord_group.as_deref().unwrap_or(""));
                        if !same && crate::flags::flags().weakscan_contiguous {
                            break;
                        }
                    }
                }
            }
        }
        if exit_sign.is_none() {
            let upto = passed.len().saturating_sub(1);
            for n in passed[..upto].iter().rev() {
                match ord_sign(*n, to_meta) {
                    Some(sign) if sign != 0 => {
                        exit_sign = Some(sign);
                        break;
                    }
                    Some(_) => continue,
                    None => {
                        let same = matches!((to_meta, *n), (Some(a), Some(b))
                            if !a.route.is_empty() && a.route == b.route
                                && a.ord_group.as_deref().unwrap_or("")
                                    == b.ord_group.as_deref().unwrap_or(""));
                        if !same && crate::flags::flags().weakscan_contiguous {
                            break;
                        }
                    }
                }
            }
        }
    }
    if let (Some(dir), Some(sign)) = (from_meta.and_then(|m| m.entry_dir), entry_sign) {
        if sign != 0 && sign as f64 != dir {
            return None;
        }
    }
    if let (Some(dir), Some(sign)) = (to_meta.and_then(|m| m.exit_dir), exit_sign) {
        if sign != 0 && sign as f64 != dir {
            return None;
        }
    }
    let mut etc_restricted = from_meta.map(|m| m.entry.as_deref()) == Some(Some("etc"))
        || to_meta.map(|m| m.exit.as_deref()) == Some(Some("etc"));
    if !etc_restricted {
        if let Some(dir) = from_meta.and_then(|m| m.entry_etc_dir) {
            etc_restricted = entry_sign.is_none() || entry_sign.unwrap() as f64 == dir;
        }
    }
    if !etc_restricted {
        if let Some(dir) = to_meta.and_then(|m| m.exit_etc_dir) {
            etc_restricted = exit_sign.is_none() || exit_sign.unwrap() as f64 == dir;
        }
    }
    if etc_restricted {
        body.fares.normal = None;
        if body.fares.etc.is_none()
            && body.fares.midnight.is_none()
            && body.fares.holiday.is_none()
        {
            return None;
        }
        let basis = body.fares.etc.or(body.fares.midnight).or(body.fares.holiday);
        body.breakdown = reconcile_breakdown(std::mem::take(&mut body.breakdown), basis);
    }
    Some(body)
}

/// get_fare_checked の1試行。(結果, FIX70 再試行可否) を返す。
/// 再試行可は方向/経路系の失敗のみ: 事前/事後の方向違反
/// (entry/exit_direction_not_allowed)、no_route_in_graph、
/// no_data。硬い遮断は再試行不可: entry/exit_not_allowed、
/// blocked_to/blocked_from（理由文字列は方向違反と同一のため
/// ここで内部的に区別する）、etc_only_endpoint、unknown_node。
fn get_fare_checked_attempt(
    store: &Store,
    graph: Option<&Graph>,
    from: &str,
    to: &str,
    vc: VehicleClass,
    fallback: bool,
    rescue_only: bool,
) -> (FareResult, bool) {
    if from == to {
        return (
            get_fare_inner(store, graph, from, to, vc, fallback, false, false),
            false,
        );
    }
    let meta_of = |id: &str| {
        store
            .meta
            .node_by_id
            .get(id)
            .map(|&i| &store.meta.nodes[i])
    };
    let from_meta = meta_of(from);
    let to_meta = meta_of(to);

    fn ord_sign(a: Option<&NodeMeta>, b: Option<&NodeMeta>) -> Option<i64> {
        let (a, b) = (a?, b?);
        if a.route.is_empty()
            || a.route != b.route
            || a.ord_group.as_deref().unwrap_or("") != b.ord_group.as_deref().unwrap_or("")
        {
            return None;
        }
        let d = b.ord? - a.ord?;
        Some(if d > 0.0 {
            1
        } else if d < 0.0 {
            -1
        } else {
            0
        })
    }
    let mut entry_sign = ord_sign(from_meta, to_meta);
    let mut exit_sign = entry_sign;
    if from_meta.map(|m| m.entry.as_deref()) == Some(Some("no")) {
        return (FareResult::Err(format!("entry_not_allowed: {from}")), false);
    }
    if to_meta.map(|m| m.exit.as_deref()) == Some(Some("no")) {
        return (FareResult::Err(format!("exit_not_allowed: {to}")), false);
    }
    // FIX68: 方向制限で到達不可の相手は迂回合成せず無回答。
    // FIX70: blocked は硬い遮断で、allowlist にあっても再試行しない。
    if let Some(fm) = from_meta {
        if fm.blocked_to.iter().any(|x| x == to)
            || to_meta.map(|m| fm.blocked_to.contains(&m.route)).unwrap_or(false)
        {
            return (
                FareResult::Err(format!("entry_direction_not_allowed: {from}")),
                false,
            );
        }
    }
    if let Some(tm) = to_meta {
        if tm.blocked_from.iter().any(|x| x == from)
            || from_meta.map(|m| tm.blocked_from.contains(&m.route)).unwrap_or(false)
        {
            return (
                FareResult::Err(format!("exit_direction_not_allowed: {to}")),
                false,
            );
        }
    }
    // 方面違反は (理由, 入口側か) を返す
    let dir_violation = |entry_sign: Option<i64>, exit_sign: Option<i64>| -> Option<(String, bool)> {
        if let (Some(dir), Some(sign)) = (from_meta.and_then(|m| m.entry_dir), entry_sign) {
            if sign != 0 && sign as f64 != dir {
                return Some((format!("entry_direction_not_allowed: {from}"), true));
            }
        }
        if let (Some(dir), Some(sign)) = (to_meta.and_then(|m| m.exit_dir), exit_sign) {
            if sign != 0 && sign as f64 != dir {
                return Some((format!("exit_direction_not_allowed: {to}"), false));
            }
        }
        None
    };
    if let Some((reason, _)) = dir_violation(entry_sign, exit_sign) {
        // 方面違反は無回答（折り返し迂回合成はしない。2026-12-22 方針）
        return (FareResult::Err(reason), true);
    }

    // ETC16: 抑制判定と揃えた前倒し判定（TS 同一）。
    let peer_sign = entry_sign;
    let etc_only_hint = from_meta.map(|m| m.entry.as_deref()) == Some(Some("etc"))
        || to_meta.map(|m| m.exit.as_deref()) == Some(Some("etc"))
        || matches!(
            (from_meta.and_then(|m| m.entry_etc_dir), peer_sign),
            (Some(dir), Some(sign)) if sign as f64 == dir
        )
        || matches!(
            (to_meta.and_then(|m| m.exit_etc_dir), peer_sign),
            (Some(dir), Some(sign)) if sign as f64 == dir
        );
    let prev_etc_only_select = ETC_ONLY_SELECT.with(|c| c.replace(etc_only_hint));
    let result = get_fare_inner(
        store,
        graph,
        from,
        to,
        vc,
        fallback,
        etc_only_hint,
        rescue_only,
    );
    ETC_ONLY_SELECT.with(|c| c.set(prev_etc_only_select));
    let mut body = match result {
        FareResult::Ok(b) => b,
        FareResult::Err(reason) => {
            // 経路系の失敗のみ再試行可。unknown_node は不可。
            let retryable = reason == "no_route_in_graph" || reason == "no_data";
            return (FareResult::Err(reason), retryable);
        }
    };
    // パスから端点方向を補完（路線跨ぎでも実方向で判定する）。
    // 方向判定修正: 最初/最後の hop 先位置の強い証拠を peer
    // 符号より優先する（実接近方向）。
    {
        let passed_ids: Vec<String> = body.passed.iter().map(|(id, _)| id.clone()).collect();
        if passed_ids.len() >= 2 {
            if let Some(s) =
                endpoint_strong_sign(store, graph, from, &passed_ids[1], true)
            {
                entry_sign = Some(s);
            }
            if let Some(s) = endpoint_strong_sign(
                store,
                graph,
                to,
                &passed_ids[passed_ids.len() - 2],
                false,
            ) {
                exit_sign = Some(s);
            }
        }
    }
    if entry_sign.is_none() || exit_sign.is_none() {
        let passed: Vec<Option<&NodeMeta>> =
            body.passed.iter().map(|(id, _)| meta_of(id)).collect();
        // 弱い証拠の補完も端点から同路線・同groupが連続する間だけ
        // （entry/exit_verdict と同一原則。ループ接近を再進入符号で
        // 誤判定しない）。
        if entry_sign.is_none() {
            for n in passed.iter().skip(1) {
                match ord_sign(from_meta, *n) {
                    Some(sign) if sign != 0 => {
                        entry_sign = Some(sign);
                        break;
                    }
                    Some(_) => continue,
                    None => {
                        // 同路線・同groupで符号未確定（同ord双子・
                        // ord欠落）は連続を切らない。それ以外は打ち切り。
                        let same = matches!((from_meta, *n), (Some(a), Some(b))
                            if !a.route.is_empty() && a.route == b.route
                                && a.ord_group.as_deref().unwrap_or("")
                                    == b.ord_group.as_deref().unwrap_or(""));
                        if !same && crate::flags::flags().weakscan_contiguous {
                            break;
                        }
                    }
                }
            }
        }
        if exit_sign.is_none() {
            let upto = passed.len().saturating_sub(1);
            for n in passed[..upto].iter().rev() {
                match ord_sign(*n, to_meta) {
                    Some(sign) if sign != 0 => {
                        exit_sign = Some(sign);
                        break;
                    }
                    Some(_) => continue,
                    None => {
                        let same = matches!((to_meta, *n), (Some(a), Some(b))
                            if !a.route.is_empty() && a.route == b.route
                                && a.ord_group.as_deref().unwrap_or("")
                                    == b.ord_group.as_deref().unwrap_or(""));
                        if !same && crate::flags::flags().weakscan_contiguous {
                            break;
                        }
                    }
                }
            }
        }
    }
    // 経路全体の方向違反の事後判定（端点判定・折り返し不可・
    // 跳躍展開の端点通過）。候補段で次善探索に回すのが本筋で、
    // ここは最終防衛。違反は方向理由で無回答化し、再試行対象に
    // 含める（折り返し迂回合成はしない。2026-12-22 方針）。
    {
        let passed_ids: Vec<String> = body.passed.iter().map(|(id, _)| id.clone()).collect();
        if let Some((_pos, kind)) =
            path_direction_violation(
                store,
                graph,
                from,
                to,
                &passed_ids,
                fallback || rescue_only,
                Some(vc),
            )
        {
            let reason = if kind == "exit" {
                format!("exit_direction_not_allowed: {to}")
            } else {
                format!("entry_direction_not_allowed: {from}")
            };
            return (FareResult::Err(reason), true);
        }
    }
    if let Some((reason, _)) = dir_violation(entry_sign, exit_sign) {
        return (FareResult::Err(reason), true);
    }
    let mut etc_restricted = from_meta.map(|m| m.entry.as_deref()) == Some(Some("etc"))
        || to_meta.map(|m| m.exit.as_deref()) == Some(Some("etc"));
    if !etc_restricted {
        if let Some(dir) = from_meta.and_then(|m| m.entry_etc_dir) {
            etc_restricted = entry_sign.is_none() || entry_sign.unwrap() as f64 == dir;
        }
    }
    if !etc_restricted {
        if let Some(dir) = to_meta.and_then(|m| m.exit_etc_dir) {
            etc_restricted = exit_sign.is_none() || exit_sign.unwrap() as f64 == dir;
        }
    }
    if etc_restricted {
        body.fares.normal = None;
        if body.fares.normal.is_none()
            && body.fares.etc.is_none()
            && body.fares.midnight.is_none()
            && body.fares.holiday.is_none()
        {
            return (FareResult::Err("etc_only_endpoint".to_string()), false);
        }
        // 内訳は全消去せず残す。fare_share は通常料金基準の按分なので、
        // 抑制後の基準料金（etc、無ければ midnight/holiday）へ比例
        // 再配分して合計を一致させる。
        let basis = body.fares.etc.or(body.fares.midnight).or(body.fares.holiday);
        body.breakdown = reconcile_breakdown(std::mem::take(&mut body.breakdown), basis);
    }
    (FareResult::Ok(body), false)
}
pub fn to_class_result(result: FareResult) -> crate::shard::ClassResult {
    match result {
        FareResult::Err(reason) => crate::shard::ClassResult::Err { reason },
        FareResult::Ok(body) => crate::shard::ClassResult::Ok {
            source: body.source,
            fares: body.fares,
            distance_km: body.distance_km,
            passed: body.passed,
            breakdown: body.breakdown,
        },
    }
}

// Arc は将来の共有用（現状未使用警告回避）
#[allow(dead_code)]
fn _arc_marker(_: Arc<str>) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn fs(normal: Option<f64>, etc: Option<f64>) -> FareSet {
        FareSet { normal, etc, midnight: None, holiday: None }
    }

    // ETC優先OFF（既定・通常優先）が 7e194d8 以前の意味論に
    // 戻ることの固定。辞書式キー自体は通常→ETC→距離だが、
    // leg候補選択は旧意味論どおり通常のみ（同額先勝ち）。
    #[test]
    fn normal_priority_is_default_semantics() {
        assert!(!etc_priority(), "既定は通常優先");
        // キー: 通常が安い方が勝つ（ETCが高くても）
        let cheap_normal = fs(Some(900.0), Some(1000.0));
        let cheap_etc = fs(Some(1000.0), Some(800.0));
        assert!(fare_key_with(false, &cheap_normal, 10.0) < fare_key_with(false, &cheap_etc, 10.0));
        assert!(fare_key_with(true, &cheap_etc, 10.0) < fare_key_with(true, &cheap_normal, 10.0));
        // null は最悪
        assert!(fare_key_with(false, &fs(None, Some(1.0)), 0.0) > fare_key_with(false, &fs(Some(99999.0), None), 0.0));
        // normal_pool_fix の null 原則: 主スロット null は INF で
        // 主スロット持ちを押しのけない（上）。両方 null のときだけ
        // 次スロット（ETC）で比べる（idx1352型）。
        assert!(fare_key_with(false, &fs(None, Some(100.0)), 0.0) < fare_key_with(false, &fs(None, Some(200.0)), 0.0));
        // leg候補: 通常のみで比べ、同額ならETCが安くても置換しない
        assert!(leg_candidate_better(&cheap_normal, 10.0, &cheap_etc, 10.0));
        assert!(!leg_candidate_better(&fs(Some(1000.0), Some(700.0)), 5.0, &cheap_etc, 10.0));
        // 国道7号合成: 基準は通常。ETCだけ安く通常が上がる合成は不採用
        assert!(!synth_strictly_better(&fs(Some(1000.0), Some(900.0)), &fs(Some(1010.0), Some(800.0))));
        // 通常もETCも下がる合成は採用
        assert!(synth_strictly_better(&fs(Some(1000.0), Some(900.0)), &fs(Some(990.0), Some(890.0))));
        // 通常が下がってもETCが上がる合成は不採用（全スロット非悪化）
        assert!(!synth_strictly_better(&fs(Some(1000.0), Some(900.0)), &fs(Some(990.0), Some(950.0))));
    }

    // TS/Rust食い違い97件仕分け（2026-12-26）でRust誤りとされた
    // base候補欠落の代表3組。トップレベル（depth=0）で回答できる
    // ことを固定する。AKITA-01>STN-033 は最終段救済で回答する
    // （部分区間 depth=1 では救済を使わない）。実データが要るため
    // RSFARE_TEST_DATA_DIR 未設定時はスキップする。
    #[test]
    fn base_answers_for_rust_mismatch_representatives() {
        let Ok(data_dir) = std::env::var("RSFARE_TEST_DATA_DIR") else {
            return;
        };
        let mut store = crate::data::load_store(std::path::Path::new(&data_dir))
            .expect("load test data");
        store.build_proxy_weights();
        let graph = store.graph.as_ref();
        for (from, to, vc) in [
            ("YAMAGATA-10", "STN-150", VehicleClass::Medium),
            ("YAMAGATA-12", "STN-033", VehicleClass::Medium),
            ("AKITA-01", "STN-033", VehicleClass::Ordinary),
        ] {
            match get_fare_checked(&store, graph, from, to, vc, 0) {
                FareResult::Ok(body) => {
                    assert!(body.distance_km.is_some(), "{from}->{to} distance");
                    assert!(body_physical_ok(graph, &body), "{from}->{to} physical");
                    assert!(
                        body.fares.normal.is_some() || body.fares.etc.is_some(),
                        "{from}->{to} base fare"
                    );
                }
                FareResult::Err(reason) => {
                    panic!("{from}->{to} must answer, got {reason}")
                }
            }
        }
    }

    // 国道7号合成 leg への岩国上限（2026-12-26）。C版範囲是正72d
    // の岩国ban判定で新規超過82件が全件 route7_synth だった代表組:
    // 亘理（JOBAN-22）→出島（DEJIMA-01）特大は合成 leg が岩国区間
    // を通り通常88,300円だったが、岩国辺を除いた leg 再計算で
    // 上限され ban 料金86,580円になる。距離・表示経路は合成のまま、
    // breakdown 合計は上限後の通常料金に一致する。
    #[test]
    fn iwakuni_cap_on_route7_synth_leg() {
        let Ok(data_dir) = std::env::var("RSFARE_TEST_DATA_DIR") else {
            return;
        };
        let mut store = crate::data::load_store(std::path::Path::new(&data_dir))
            .expect("load test data");
        store.build_proxy_weights();
        let graph = store.graph.as_ref();
        // 方向判定修正（2026-12-27）で base 候補生成が変わり、
        // トップレベルでは base（1598.7km）が合成（1636.3km）より
        // 短いため採用規則（迂回して安くする採用はしない）で合成は
        // 採用されなくなった。岩国上限そのものは合成候補を直接
        // 検証する。
        let body = route7_synth_candidate(&store, graph, "JOBAN-22", "DEJIMA-01", VehicleClass::ExtraLarge)
            .expect("route7 synth candidate must exist");
        assert_eq!(body.distance_km, Some(1636.3));
        assert_eq!(body.fares.normal, Some(86580.0));
        assert_eq!(body.fares.etc, Some(86180.0));
        assert_eq!(body.fares.midnight, Some(82530.0));
        assert_eq!(body.fares.holiday, None);
        let ids: Vec<&str> = body.passed.iter().map(|(id, _)| id.as_str()).collect();
        assert!(
            ids.windows(2).any(|w| is_route7_hop(w[0], w[1])),
            "synth route must keep route7 hop"
        );
        // breakdown 合計の上限後料金への一致は get_fare_wrapper の
        // reconcile が担う（合成候補単体では上限前の合計）。
        assert!(!body.breakdown.is_empty());
    }

    // kv 探索高速化（2026-12-30）: banned 事前解析が従来の
    // format! 照合と一致すること、状態分解・再構築が
    // format_state_b / parse_state_b と往復すること。
    #[test]
    fn kv_fast_banned_and_state_roundtrip() {
        let banned: HashSet<String> = [
            "kv:STN-001>AKITA-01".to_string(),
            "kv:*>STN-062".to_string(),
            "graph:A-01>B-02".to_string(),
            "portal:P-01>P-02".to_string(),
        ]
        .into_iter()
        .collect();
        let parsed = parse_banned(&banned).expect("parseable banned");
        for (kind, u, v) in [
            (ChainKind::Kv, "STN-001", "AKITA-01"),
            (ChainKind::Kv, "OTHER-01", "STN-062"),
            (ChainKind::Graph, "OTHER-01", "STN-062"),
            (ChainKind::Graph, "A-01", "B-02"),
            (ChainKind::Kv, "A-01", "B-02"),
            (ChainKind::Portal, "P-01", "P-02"),
            (ChainKind::Flat, "P-01", "P-02"),
        ] {
            let legacy = banned.contains(&format!("{}:{}>{}", kind.name(), u, v))
                || (kind == ChainKind::Kv && banned.contains(&format!("kv:*>{}", v)));
            let fast = banned_hit(
                &relevant_banned(&parsed, kv_intern_node(u)),
                kind,
                kv_intern_node(v),
            );
            assert_eq!(legacy, fast, "{kind:?} {u}>{v}");
        }
        // 解析できない形は legacy 照合へ落とす
        let weird: HashSet<String> = ["kv:A>B>C".to_string()].into_iter().collect();
        assert!(parse_banned(&weird).is_none());

        // 状態の分解・再構築の往復
        for text in [
            format_state_b(Some("SHUTOKO"), "STN-001", ""),
            format_state_b(Some("SHUTOKO"), "STN-001", "HANSHIN,SHUTOKO"),
            format_state_b(None, "", "HANSHIN"),
            format_state_b(None, "", ""),
        ] {
            let id = kv_intern_state(&text);
            let (net, start, used) = kv_state_info(id);
            assert_eq!(kv_construct_state(net, start, used), id, "{text:?}");
            assert_eq!(&*kv_state_str(id), text.as_str());
        }
        // used_insert の id 版は文字列版と一致する
        let used = kv_intern_used("HANSHIN,SHUTOKO");
        let net = kv_intern_net("NAGOYA");
        assert_eq!(
            &*kv_used_str(kv_used_insert(used, net)),
            used_insert_csv("HANSHIN,SHUTOKO", "NAGOYA").as_str()
        );
        assert_eq!(kv_used_insert(used, kv_intern_net("HANSHIN")), used);
        assert!(kv_used_contains(used, kv_intern_net("SHUTOKO")));
        assert!(!kv_used_contains(used, net));
    }
}
