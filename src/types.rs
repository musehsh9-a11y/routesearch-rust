// types.ts の移植（事前計算に必要な型のみ。Env/KV 等は対象外）
use indexmap::IndexMap;
use std::sync::Arc as Rc;

/// 高速ハッシャ（FxHash 相当）。反復順に依存しないキャッシュ/参照専用マップにのみ使う。
/// （HashMap の反復順が答えに影響しうる箇所では使わない）
#[derive(Default)]
pub struct FxHasher {
    hash: u64,
}

const FX_SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;

impl FxHasher {
    #[inline]
    fn add(&mut self, w: u64) {
        self.hash = (self.hash.rotate_left(5) ^ w).wrapping_mul(FX_SEED);
    }
}

impl std::hash::Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for c in &mut chunks {
            self.add(u64::from_le_bytes(c.try_into().unwrap()));
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            let mut buf = [0u8; 8];
            buf[..rem.len()].copy_from_slice(rem);
            self.add(u64::from_le_bytes(buf));
        }
    }
    #[inline]
    fn write_u8(&mut self, n: u8) {
        self.add(n as u64);
    }
    #[inline]
    fn write_u16(&mut self, n: u16) {
        self.add(n as u64);
    }
    #[inline]
    fn write_u32(&mut self, n: u32) {
        self.add(n as u64);
    }
    #[inline]
    fn write_u64(&mut self, n: u64) {
        self.add(n);
    }
    #[inline]
    fn write_usize(&mut self, n: usize) {
        self.add(n as u64);
    }
}

pub type FxBuildHasher = std::hash::BuildHasherDefault<FxHasher>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VehicleClass {
    Light = 0,
    Ordinary = 1,
    Medium = 2,
    Large = 3,
    ExtraLarge = 4,
}

pub const VEHICLE_CLASSES: [VehicleClass; 5] = [
    VehicleClass::Light,
    VehicleClass::Ordinary,
    VehicleClass::Medium,
    VehicleClass::Large,
    VehicleClass::ExtraLarge,
];

impl VehicleClass {
    pub fn name(self) -> &'static str {
        match self {
            VehicleClass::Light => "light",
            VehicleClass::Ordinary => "ordinary",
            VehicleClass::Medium => "medium",
            VehicleClass::Large => "large",
            VehicleClass::ExtraLarge => "extra_large",
        }
    }
    pub fn from_name(s: &str) -> Option<VehicleClass> {
        VEHICLE_CLASSES.iter().copied().find(|c| c.name() == s)
    }
    pub fn idx(self) -> usize {
        self as usize
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RateClass {
    Normal,
    Near,
    BSection,
    Special,
    Kanmon,
    Hannawa,
    Okinawa,
}

impl RateClass {
    pub fn from_name(s: &str) -> RateClass {
        match s {
            "normal" => RateClass::Normal,
            "near" => RateClass::Near,
            "b_section" => RateClass::BSection,
            "special" => RateClass::Special,
            "kanmon" => RateClass::Kanmon,
            "hannawa" => RateClass::Hannawa,
            "okinawa" => RateClass::Okinawa,
            // TS は cls as RateClass で素通しし、未知値は RATES 引きで落ちる。
            // 実データの parts は上記7種のみ（確認済み）。
            other => panic!("unknown rate class: {other}"),
        }
    }
}

/// fare_engine のセグメント: (km, rate_class, route?)
#[derive(Clone, Debug)]
pub struct Segment {
    pub km: f64,
    pub cls: RateClass,
    pub route: Option<Rc<str>>,
}

/// 経路ステップ: セグメント + 端点施設名
#[derive(Clone, Debug)]
pub struct Step {
    pub km: f64,
    pub cls: RateClass,
    pub route: Rc<str>,
    pub from_fac: Rc<str>,
    pub to_fac: Rc<str>,
}

/// KV ペア表の値（x は etc_uturn_fare のみ使う）
#[derive(Clone, Copy, Debug, Default)]
pub struct PairFare {
    pub n: Option<f64>,
    pub e: Option<f64>,
    pub m: Option<f64>,
    pub h: Option<f64>,
    pub d: Option<f64>,
    pub etc_uturn_fare: Option<f64>,
    /// FIX79: 公表ペア逆方向ミラー (r=1)。直接ペア引き専用で合成 leg には使わない。
    pub mirror: bool,
}

#[derive(Clone, Debug)]
pub struct NodeMeta {
    pub id: String,
    pub name: String,
    pub route: String,
    pub route_name: String,
    pub company: String,
    pub kind: String,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub entry: Option<String>,
    pub exit: Option<String>,
    pub entry_dir: Option<f64>,
    pub exit_dir: Option<f64>,
    pub entry_etc_dir: Option<f64>,
    pub exit_etc_dir: Option<f64>,
    pub ord_group: Option<String>,
    pub ord: Option<f64>,
    /// full / half / etc_only 等（方向判定の折り返し可否に使う）
    pub access: Option<String>,
    /// FIX68: 方向制限で到達不可の相手 (ノードID or 路線ID)
    pub blocked_to: Vec<String>,
    pub blocked_from: Vec<String>,
    /// endpoint_portal_block: 旅程端点（一般道出入）から使えない
    /// 最初/最後の hop 列。要素はノードID or 路線IDで、経路の
    /// 先頭（entry）/末尾（exit）直後の列と前方一致したら違反。
    /// 中間通過（JCT接続）には適用しない（entry/exit_verdict は
    /// 旅程端点に対してのみ呼ばれる）。
    pub entry_blocked_hops: Vec<Vec<String>>,
    pub exit_blocked_hops: Vec<Vec<String>>,
}

#[derive(Clone, Debug)]
pub struct GraphNodeMeta {
    pub name: String,
    pub route: String,
    pub company: String,
    pub kind: String,
}

/// M:graph の parts 1要素: [km, rate_class, zone_unresolved]
pub type GraphPart = (f64, RateClass, bool);

#[derive(Clone, Debug)]
pub struct GraphEdge {
    pub a: String,
    pub b: String,
    pub km: f64,
    pub route: String,
    pub parts: Vec<GraphPart>,
    pub ns: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct GraphData {
    pub nodes: IndexMap<String, GraphNodeMeta, crate::types::FxBuildHasher>,
    pub edges: Vec<GraphEdge>,
    pub restricted_pairs: Vec<((String, String), (String, String))>,
    pub transitions: IndexMap<String, Vec<(String, String)>>,
    pub same_road_pairs: Vec<(String, String)>,
}

#[derive(Clone, Debug)]
pub struct FixedGateway {
    pub node: String,
    pub graph_node: String,
}

#[derive(Clone, Debug)]
pub struct FixedPortal {
    pub a: String,
    pub b: String,
}

#[derive(Clone, Debug)]
pub struct FlatNetwork {
    pub name: String,
    /// 車種 index 順。未登録は None
    pub fares: [Option<f64>; 5],
    /// FIX68: 定額ネットの深夜/休日料金 (福岡・北九州 ETC時間帯割引)
    pub fares_midnight: [Option<f64>; 5],
    pub fares_holiday: [Option<f64>; 5],
}

#[derive(Clone, Debug)]
pub struct PairNetwork {
    pub name: String,
    pub nodes: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct FixedData {
    pub networks: IndexMap<String, FlatNetwork, crate::types::FxBuildHasher>,
    pub node_network: IndexMap<String, String, crate::types::FxBuildHasher>,
    pub gateways: Option<IndexMap<String, Vec<FixedGateway>, crate::types::FxBuildHasher>>,
    pub pair_networks: Option<IndexMap<String, PairNetwork, crate::types::FxBuildHasher>>,
    pub portals: Option<Vec<FixedPortal>>,
}

#[derive(Clone, Debug)]
pub struct MatrixData {
    pub pairs: std::collections::HashMap<String, f64>,
    // endpoint_offsets は FIX44-A' で接続しないため保持のみ（未使用）
    #[allow(dead_code)]
    pub endpoint_offsets: IndexMap<String, f64, crate::types::FxBuildHasher>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct FareSet {
    pub normal: Option<f64>,
    pub etc: Option<f64>,
    pub midnight: Option<f64>,
    pub holiday: Option<f64>,
}

/// JS Math.round 互換（0.5 は +∞ 方向）。対象は非負値が前提だが一般形で実装。
pub fn js_round(x: f64) -> f64 {
    // Math.round は -0.5..0 で -0 を返す等、厳密には floor(x+0.5) と
    // 大きな値で差が出る。本エンジンの対象（距離・座標・料金）では
    // floor(x + 0.5) で一致する範囲のみ使われる。
    (x + 0.5).floor()
}

/// JS String(number) 互換のうち、本エンジンで使う範囲（座標キー生成）。
/// 整数値は小数点なし、それ以外は最短往復表現（Rust Display と一致する範囲）。
pub fn js_num_str(x: f64) -> String {
    if x == x.trunc() && x.abs() < 1e21 {
        format!("{}", x as i64)
    } else {
        format!("{x}")
    }
}
