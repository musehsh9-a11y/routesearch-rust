// データ読み込み。TS の FileStore + assemble 相当を全データ常駐に置き換える。
// 対応する入力:
//   (a) api/data 形式: kv_meta.json（[{key,value}]、value は JSON 文字列）
//       + kv_shards_000..255.json（[{key:"shard:n", value: JSON文字列}]）
//   (b) assemble 済み形式: nodes.json / graph.json / fixed.json / info.json /
//       matrix.json + kv_shards_*.json
// ペア表の走査順（kvOut の Object.entries 順）は JSON の記載順を保持する。
use crate::graph::Graph;
use crate::types::*;
use indexmap::IndexMap;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;

pub struct Meta {
    pub nodes: Vec<NodeMeta>,
    pub node_by_id: HashMap<String, usize, FxBuildHasher>,
    pub graph_data: Option<GraphData>,
    pub fixed: Option<FixedData>,
    pub data_version: String,
    pub matrix: Option<MatrixData>,
    /// FIX70: 限定フォールバック allowlist (M:fallback_allow)。
    /// (from, to, 車種idx) で、車種idx は VehicleClass::idx()
    /// (0=light, 1=ordinary, 2=medium, 3=large, 4=extra_large)。
    /// キーが無い旧データでは空 = フォールバック全面無効 (.68 挙動)。
    pub fallback_allow: HashSet<(String, String, u8), FxBuildHasher>,
    /// FIX70: allowlist の基準データ版 (M:fallback_allow の base)。
    /// 判定には使わず、データ検証・報告用に保持する。
    #[allow(dead_code)]
    pub fallback_allow_base: Option<String>,
    /// FIX80: ノード×路線位置表 (M:route_positions)。
    /// (node, route, ord_group) -> 位置。生成側が決定的に導出した
    /// 強い証拠（primary/portal/same_facility/same_coord）のみを
    /// 入れる。edge_bracket（補間推定）は入れない。
    /// キーが無い旧データでは空（従来の射影補完に落ちる）。
    pub route_positions_exact:
        HashMap<(String, String, String), f64, FxBuildHasher>,
}

/// ペア表: from -> [(to, 車種別エントリ)]（記載順保持）+ 高速引き用索引
pub struct PairTable {
    pub outs: IndexMap<String, Vec<(String, [Option<PairFare>; 5])>, FxBuildHasher>,
    index: HashMap<String, HashMap<String, [Option<PairFare>; 5], FxBuildHasher>, FxBuildHasher>,
}

impl PairTable {
    pub fn get(&self, from: &str, to: &str, vc: VehicleClass) -> Option<PairFare> {
        // FIX79: ミラーは合成 leg・被覆・ガード確認では見えない。
        self.get_direct(from, to, vc).filter(|e| !e.mirror)
    }
    pub fn get_direct(&self, from: &str, to: &str, vc: VehicleClass) -> Option<PairFare> {
        self.index
            .get(from)
            .and_then(|tos| tos.get(to))
            .and_then(|classes| classes[vc.idx()])
    }
    pub fn outs_of(&self, from: &str) -> Option<&Vec<(String, [Option<PairFare>; 5])>> {
        self.outs.get(from)
    }
}

/// クエリ非依存の静的構造（TS は呼び出しごとに再構築するが結果は同一。
/// Rust では一度だけ構築して共有する。答え不変の高速化）。
pub struct Statics {
    pub region_of: IndexMap<String, String, crate::types::FxBuildHasher>,
    pub portal_adj: IndexMap<String, Vec<String>, crate::types::FxBuildHasher>,
    pub flat_members: IndexMap<String, Vec<String>, crate::types::FxBuildHasher>,
    pub net_node_sets: IndexMap<String, HashSet<String, FxBuildHasher>, FxBuildHasher>,
    pub identity_members: HashMap<String, Vec<String>, FxBuildHasher>,
    pub terminal_nets: IndexMap<String, PairNetwork, crate::types::FxBuildHasher>,
    /// 方向判定用の路線位置表: (route, ord_group) -> ord 昇順の
    /// (ord, lat, lon) 列。JCT・都市高速ノードなど路線メタを持たない
    /// ノードの路線上の位置を座標射影で推定するために使う
    /// （2026-12-27 方向判定修正。データ生成側のノード×路線位置表が
    /// 無い範囲のエンジン側補完）。
    pub route_positions: HashMap<(String, String), Vec<(f64, f64, f64)>, FxBuildHasher>,
    pub id: u64,
}

/// breakdown 用の路線情報（TS fare.ts routeInfo 相当。TS は Meta ごとに
/// メモ化、Rust はロード時に一度だけ構築する）。
pub struct RouteInfo {
    /// route_id -> nodes/fixed 由来の名称（名称表に無い場合のフォールバック）
    pub name_by_route: HashMap<String, String>,
    /// route_id -> 正規会社。ノード路線は先頭ノードの会社、ネットワークID
    /// （SHUTOKO 等）は構成ノードの会社多数決
    pub company_by_route: HashMap<String, String>,
    /// ノードID -> 所属ペアネットワークID列（pair_networks 記載順）
    pub pair_nets_by_node: HashMap<String, Vec<String>>,
    /// ペアネットワークID -> 構成ノード数（共有ネット選択の特異性判定用）
    pub pair_net_size: HashMap<String, usize>,
}

fn build_route_info(nodes: &[NodeMeta], node_by_id: &HashMap<String, usize, FxBuildHasher>, fixed: &Option<FixedData>) -> RouteInfo {
    let mut name_by_route: HashMap<String, String> = HashMap::new();
    let mut company_by_route: HashMap<String, String> = HashMap::new();
    for n in nodes {
        if n.route.is_empty() {
            continue;
        }
        name_by_route.entry(n.route.clone()).or_insert_with(|| n.route_name.clone());
        company_by_route.entry(n.route.clone()).or_insert_with(|| n.company.clone());
    }
    let mut pair_nets_by_node: HashMap<String, Vec<String>> = HashMap::new();
    let mut pair_net_size: HashMap<String, usize> = HashMap::new();
    if let Some(fixed) = fixed {
        // TS memberCompany: 構成ノード順に数え、同数は先出を優先（Map 挿入順）
        let member_company = |members: &[String]| -> Option<String> {
            let mut counts: IndexMap<&str, usize> = IndexMap::new();
            for id in members {
                if let Some(&i) = node_by_id.get(id) {
                    let c = nodes[i].company.as_str();
                    if !c.is_empty() {
                        *counts.entry(c).or_insert(0) += 1;
                    }
                }
            }
            let mut best: Option<&str> = None;
            let mut best_n = 0usize;
            for (c, n) in &counts {
                if *n > best_n {
                    best = Some(c);
                    best_n = *n;
                }
            }
            best.map(|c| c.to_string())
        };
        if let Some(pair_networks) = &fixed.pair_networks {
            for (net, info) in pair_networks {
                name_by_route.entry(net.clone()).or_insert_with(|| info.name.clone());
                // ノード路線でもあるID（BANTAN 等）は路線側の会社を優先する
                if !company_by_route.contains_key(net) {
                    if let Some(c) = member_company(&info.nodes) {
                        company_by_route.insert(net.clone(), c);
                    }
                }
                pair_net_size.insert(net.clone(), info.nodes.len());
                for id in &info.nodes {
                    pair_nets_by_node.entry(id.clone()).or_default().push(net.clone());
                }
            }
        }
        let mut flat_members: IndexMap<&str, Vec<String>> = IndexMap::new();
        for (node, net) in &fixed.node_network {
            flat_members.entry(net.as_str()).or_default().push(node.clone());
        }
        for (net, info) in &fixed.networks {
            name_by_route.entry(net.clone()).or_insert_with(|| info.name.clone());
            if !company_by_route.contains_key(net) {
                let empty: Vec<String> = Vec::new();
                let members = flat_members.get(net.as_str()).unwrap_or(&empty);
                if let Some(c) = member_company(members) {
                    company_by_route.insert(net.clone(), c);
                }
            }
        }
    }
    RouteInfo {
        name_by_route,
        company_by_route,
        pair_nets_by_node,
        pair_net_size,
    }
}

pub struct Store {
    pub meta: Meta,
    pub graph: Option<Graph>,
    pub pairs: PairTable,
    pub statics: Statics,
    /// breakdown 用路線情報（TS routeInfo 相当）
    pub route_info: RouteInfo,
    /// 代理コスト重み（車種別、Graph.weights_for の結果）
    pub proxy_weights: Option<[Vec<f64>; 5]>,
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or("").to_string()
}
fn opt_s(v: &Value) -> Option<String> {
    v.as_str().map(|x| x.to_string())
}
fn opt_f(v: &Value) -> Option<f64> {
    v.as_f64()
}

fn parse_hops(v: &Value) -> Vec<Vec<String>> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|seq| {
                    seq.as_array()
                        .map(|s2| s2.iter().map(|x| s(x)).collect::<Vec<String>>())
                })
                .filter(|seq| !seq.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn parse_nodes(v: &Value) -> Vec<NodeMeta> {
    let arr = v.get("nodes").and_then(|x| x.as_array());
    let mut out = Vec::new();
    if let Some(arr) = arr {
        for n in arr {
            out.push(NodeMeta {
                id: s(&n["id"]),
                name: s(&n["name"]),
                route: s(&n["route"]),
                route_name: s(&n["route_name"]),
                company: s(&n["company"]),
                kind: s(&n["kind"]),
                lat: opt_f(&n["lat"]),
                lon: opt_f(&n["lon"]),
                entry: opt_s(&n["entry"]),
                exit: opt_s(&n["exit"]),
                entry_dir: opt_f(&n["entry_dir"]),
                exit_dir: opt_f(&n["exit_dir"]),
                entry_etc_dir: opt_f(&n["entry_etc_dir"]),
                exit_etc_dir: opt_f(&n["exit_etc_dir"]),
                ord_group: opt_s(&n["ord_group"]),
                ord: opt_f(&n["ord"]),
                access: opt_s(&n["access"]),
                blocked_to: n["blocked_to"]
                    .as_array()
                    .map(|a| a.iter().map(|x| s(x)).collect())
                    .unwrap_or_default(),
                blocked_from: n["blocked_from"]
                    .as_array()
                    .map(|a| a.iter().map(|x| s(x)).collect())
                    .unwrap_or_default(),
                entry_blocked_hops: parse_hops(&n["entry_blocked_hops"]),
                exit_blocked_hops: parse_hops(&n["exit_blocked_hops"]),
            });
        }
    }
    out
}

fn parse_graph(v: &Value) -> GraphData {
    let mut nodes: IndexMap<String, GraphNodeMeta, crate::types::FxBuildHasher> = IndexMap::default();
    if let Some(obj) = v.get("nodes").and_then(|x| x.as_object()) {
        for (id, m) in obj {
            nodes.insert(
                id.clone(),
                GraphNodeMeta {
                    name: s(&m["name"]),
                    route: s(&m["route"]),
                    company: s(&m["company"]),
                    kind: s(&m["kind"]),
                },
            );
        }
    }
    let mut edges = Vec::new();
    if let Some(arr) = v.get("edges").and_then(|x| x.as_array()) {
        for e in arr {
            let mut parts = Vec::new();
            if let Some(ps) = e.get("parts").and_then(|x| x.as_array()) {
                for p in ps {
                    let km = p.get(0).and_then(|x| x.as_f64()).unwrap_or(0.0);
                    let cls = p.get(1).and_then(|x| x.as_str()).unwrap_or("normal");
                    let unresolved = p.get(2).and_then(|x| x.as_bool()).unwrap_or(false);
                    parts.push((km, RateClass::from_name(cls), unresolved));
                }
            }
            edges.push(GraphEdge {
                a: s(&e["a"]),
                b: s(&e["b"]),
                km: e["km"].as_f64().unwrap_or(0.0),
                route: s(&e["route"]),
                parts,
                ns: opt_f(&e["ns"]),
            });
        }
    }
    let pair2 = |v: &Value| -> (String, String) {
        (
            v.get(0).and_then(|x| x.as_str()).unwrap_or("").to_string(),
            v.get(1).and_then(|x| x.as_str()).unwrap_or("").to_string(),
        )
    };
    let mut restricted_pairs = Vec::new();
    if let Some(arr) = v.get("restricted_pairs").and_then(|x| x.as_array()) {
        for p in arr {
            if let (Some(a), Some(b)) = (p.get(0), p.get(1)) {
                restricted_pairs.push((pair2(a), pair2(b)));
            }
        }
    }
    let mut transitions: IndexMap<String, Vec<(String, String)>> = IndexMap::new();
    if let Some(obj) = v.get("transitions").and_then(|x| x.as_object()) {
        for (member, pairs) in obj {
            let mut list = Vec::new();
            if let Some(arr) = pairs.as_array() {
                for p in arr {
                    list.push(pair2(p));
                }
            }
            transitions.insert(member.clone(), list);
        }
    }
    let mut same_road_pairs = Vec::new();
    if let Some(arr) = v.get("same_road_pairs").and_then(|x| x.as_array()) {
        for p in arr {
            same_road_pairs.push(pair2(p));
        }
    }
    GraphData {
        nodes,
        edges,
        restricted_pairs,
        transitions,
        same_road_pairs,
    }
}

fn parse_fixed(v: &Value) -> FixedData {
    let mut networks: IndexMap<String, FlatNetwork, crate::types::FxBuildHasher> = IndexMap::default();
    if let Some(obj) = v.get("networks").and_then(|x| x.as_object()) {
        for (id, net) in obj {
            let parse_fares = |key: &str| {
                let mut fares = [None; 5];
                if let Some(f) = net.get(key).and_then(|x| x.as_object()) {
                    for (cls, val) in f {
                        if let Some(vc) = VehicleClass::from_name(cls) {
                            fares[vc.idx()] = val.as_f64();
                        }
                    }
                }
                fares
            };
            networks.insert(
                id.clone(),
                FlatNetwork {
                    name: s(&net["name"]),
                    fares: parse_fares("fares"),
                    fares_midnight: parse_fares("fares_midnight"),
                    fares_holiday: parse_fares("fares_holiday"),
                },
            );
        }
    }
    let mut node_network: IndexMap<String, String, crate::types::FxBuildHasher> = IndexMap::default();
    if let Some(obj) = v.get("node_network").and_then(|x| x.as_object()) {
        for (node, net) in obj {
            node_network.insert(node.clone(), s(net));
        }
    }
    let gateways = v.get("gateways").and_then(|g| g.as_object()).map(|obj| {
        let mut out: IndexMap<String, Vec<FixedGateway>, crate::types::FxBuildHasher> = IndexMap::default();
        for (net, list) in obj {
            let mut gws = Vec::new();
            if let Some(arr) = list.as_array() {
                for g in arr {
                    gws.push(FixedGateway {
                        node: s(&g["node"]),
                        graph_node: s(&g["graph_node"]),
                    });
                }
            }
            out.insert(net.clone(), gws);
        }
        out
    });
    let pair_networks = v
        .get("pair_networks")
        .and_then(|g| g.as_object())
        .map(|obj| {
            let mut out: IndexMap<String, PairNetwork, crate::types::FxBuildHasher> = IndexMap::default();
            for (net, info) in obj {
                let nodes = info
                    .get("nodes")
                    .and_then(|x| x.as_array())
                    .map(|arr| arr.iter().map(|x| s(x)).collect())
                    .unwrap_or_default();
                out.insert(
                    net.clone(),
                    PairNetwork {
                        name: s(&info["name"]),
                        nodes,
                    },
                );
            }
            out
        });
    let portals = v.get("portals").and_then(|g| g.as_array()).map(|arr| {
        arr.iter()
            .map(|p| FixedPortal {
                a: s(&p["a"]),
                b: s(&p["b"]),
            })
            .collect()
    });
    FixedData {
        networks,
        node_network,
        gateways,
        pair_networks,
        portals,
    }
}

fn parse_matrix(v: &Value) -> MatrixData {
    let mut pairs = HashMap::new();
    if let Some(obj) = v.get("pairs").and_then(|x| x.as_object()) {
        for (k, val) in obj {
            if let Some(f) = val.as_f64() {
                pairs.insert(k.clone(), f);
            }
        }
    }
    let mut endpoint_offsets: IndexMap<String, f64, crate::types::FxBuildHasher> = IndexMap::default();
    if let Some(obj) = v.get("endpoint_offsets").and_then(|x| x.as_object()) {
        for (k, val) in obj {
            if let Some(f) = val.as_f64() {
                endpoint_offsets.insert(k.clone(), f);
            }
        }
    }
    MatrixData {
        pairs,
        endpoint_offsets,
    }
}

fn parse_pair_entry(v: &Value) -> PairFare {
    PairFare {
        n: opt_f(&v["n"]),
        e: opt_f(&v["e"]),
        m: opt_f(&v["m"]),
        h: opt_f(&v["h"]),
        d: opt_f(&v["d"]),
        etc_uturn_fare: v
            .get("x")
            .and_then(|x| x.get("etc_uturn_fare"))
            .and_then(|x| x.as_f64()),
        mirror: v.get("r").and_then(|x| x.as_f64()).map_or(false, |x| x != 0.0),
    }
}

/// FIX70: M:fallback_allow = {"base":"2026-12-22.67",
/// "pairs":[[from,to,clsIdx],...]} を読む。キーが無ければ空。
/// キーがあるのに形式が壊れている場合は、黙って無効化して
/// 復帰対象を落とさないようエラーにする。
fn parse_fallback_allow(
    v: Option<&Value>,
) -> Result<(HashSet<(String, String, u8), FxBuildHasher>, Option<String>), String> {
    let mut out: HashSet<(String, String, u8), FxBuildHasher> = HashSet::default();
    let v = match v {
        Some(v) => v,
        None => return Ok((out, None)),
    };
    let base = v.get("base").and_then(|x| x.as_str()).map(|x| x.to_string());
    let pairs = v
        .get("pairs")
        .and_then(|x| x.as_array())
        .ok_or_else(|| "M:fallback_allow: pairs が配列でない".to_string())?;
    for (i, p) in pairs.iter().enumerate() {
        let arr = p
            .as_array()
            .filter(|a| a.len() == 3)
            .ok_or_else(|| format!("M:fallback_allow: pairs[{i}] が [from,to,clsIdx] でない"))?;
        let from = arr[0]
            .as_str()
            .ok_or_else(|| format!("M:fallback_allow: pairs[{i}][0] が文字列でない"))?;
        let to = arr[1]
            .as_str()
            .ok_or_else(|| format!("M:fallback_allow: pairs[{i}][1] が文字列でない"))?;
        let cls = arr[2]
            .as_u64()
            .filter(|c| *c < 5)
            .ok_or_else(|| format!("M:fallback_allow: pairs[{i}][2] が 0..4 でない"))?;
        out.insert((from.to_string(), to.to_string(), cls as u8));
    }
    Ok((out, base))
}

/// FIX80: M:route_positions = {"version":..., "positions":
/// {node: [{"route","group","pos","source"},...]}} を読む。
/// 強い証拠の source のみ採用する。形式が壊れていればエラー。
fn parse_route_positions(
    v: Option<&Value>,
) -> Result<HashMap<(String, String, String), f64, FxBuildHasher>, String> {
    let mut out: HashMap<(String, String, String), f64, FxBuildHasher> =
        HashMap::default();
    let v = match v {
        Some(v) => v,
        None => return Ok(out),
    };
    let positions = v
        .get("positions")
        .and_then(|x| x.as_object())
        .ok_or_else(|| "M:route_positions: positions がオブジェクトでない".to_string())?;
    for (node, list) in positions {
        let list = list
            .as_array()
            .ok_or_else(|| format!("M:route_positions: {node} が配列でない"))?;
        for item in list {
            let source = item.get("source").and_then(|x| x.as_str()).unwrap_or("");
            if !matches!(
                source,
                "primary" | "portal" | "same_facility" | "same_coord"
            ) {
                continue;
            }
            let route = item
                .get("route")
                .and_then(|x| x.as_str())
                .ok_or_else(|| format!("M:route_positions: {node} route が無い"))?;
            let group = item.get("group").and_then(|x| x.as_str()).unwrap_or("");
            let pos = item
                .get("pos")
                .and_then(|x| x.as_f64())
                .ok_or_else(|| format!("M:route_positions: {node} pos が無い"))?;
            out.insert(
                (node.clone(), route.to_string(), group.to_string()),
                pos,
            );
        }
    }
    Ok(out)
}

fn read_json_file(path: &Path) -> Result<Value, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))
}

pub fn load_store(data_dir: &Path) -> Result<Store, String> {
    // メタ取得: kv_meta.json があればそこから、無ければ個別ファイルから
    let kv_meta_path = data_dir.join("kv_meta.json");
    let (nodes_v, graph_v, fixed_v, info_v, matrix_v, fallback_allow_v, route_positions_v);
    if kv_meta_path.exists() {
        let rows = read_json_file(&kv_meta_path)?;
        let mut map: HashMap<String, String> = HashMap::new();
        if let Some(arr) = rows.as_array() {
            for row in arr {
                if let (Some(k), Some(val)) =
                    (row.get("key").and_then(|x| x.as_str()), row.get("value"))
                {
                    let text = match val.as_str() {
                        Some(t) => t.to_string(),
                        None => val.to_string(),
                    };
                    map.insert(k.to_string(), text);
                }
            }
        }
        let get = |key: &str| -> Result<Option<Value>, String> {
            match map.get(key) {
                Some(t) => serde_json::from_str(t)
                    .map(Some)
                    .map_err(|e| format!("parse {key}: {e}")),
                None => Ok(None),
            }
        };
        nodes_v = get("M:nodes")?;
        graph_v = get("M:graph")?;
        fixed_v = get("M:fixed")?;
        info_v = get("M:info")?;
        matrix_v = get("M:matrix")?;
        fallback_allow_v = get("M:fallback_allow")?;
        route_positions_v = get("M:route_positions")?;
    } else {
        let get_file = |name: &str| -> Result<Option<Value>, String> {
            let p = data_dir.join(name);
            if p.exists() {
                Ok(Some(read_json_file(&p)?))
            } else {
                Ok(None)
            }
        };
        nodes_v = get_file("nodes.json")?;
        graph_v = get_file("graph.json")?;
        fixed_v = get_file("fixed.json")?;
        info_v = get_file("info.json")?;
        matrix_v = get_file("matrix.json")?;
        fallback_allow_v = get_file("fallback_allow.json")?;
        route_positions_v = get_file("route_positions.json")?;
    }

    let nodes = nodes_v.as_ref().map(|v| parse_nodes(v)).unwrap_or_default();
    let mut node_by_id: HashMap<String, usize, FxBuildHasher> = HashMap::default();
    for (i, n) in nodes.iter().enumerate() {
        node_by_id.entry(n.id.clone()).or_insert(i);
    }
    let graph_data = graph_v.as_ref().map(|v| parse_graph(v));
    let fixed = fixed_v.as_ref().map(|v| parse_fixed(v));
    let data_version = info_v
        .as_ref()
        .and_then(|v| v.get("data_version"))
        .and_then(|x| x.as_str())
        .unwrap_or("unknown")
        .to_string();
    let matrix = matrix_v.as_ref().map(|v| parse_matrix(v));
    let (fallback_allow, fallback_allow_base) =
        parse_fallback_allow(fallback_allow_v.as_ref())?;
    let route_positions_exact =
        parse_route_positions(route_positions_v.as_ref())?;

    // ペア表シャード 0..255
    let mut outs: IndexMap<String, Vec<(String, [Option<PairFare>; 5])>, FxBuildHasher> = IndexMap::default();
    let mut index: HashMap<String, HashMap<String, [Option<PairFare>; 5], FxBuildHasher>, FxBuildHasher> = HashMap::default();
    for n in 0..256 {
        let p = data_dir.join(format!("kv_shards_{n:03}.json"));
        if !p.exists() {
            return Err(format!("kv_shards_{n:03}.json が無い: {}", data_dir.display()));
        }
        let rows = read_json_file(&p)?;
        let key = format!("shard:{n}");
        let mut shard_v: Option<Value> = None;
        if let Some(arr) = rows.as_array() {
            for row in arr {
                if row.get("key").and_then(|x| x.as_str()) == Some(key.as_str()) {
                    shard_v = match row.get("value") {
                        Some(Value::String(t)) => {
                            Some(serde_json::from_str(t).map_err(|e| {
                                format!("parse shard:{n} value: {e}")
                            })?)
                        }
                        Some(v) => Some(v.clone()),
                        None => None,
                    };
                    break;
                }
            }
        }
        let shard_v = shard_v.ok_or_else(|| format!("shard:{n} missing"))?;
        if let Some(obj) = shard_v.as_object() {
            for (from, tos) in obj {
                let mut list: Vec<(String, [Option<PairFare>; 5])> = Vec::new();
                if let Some(tos) = tos.as_object() {
                    for (to, classes) in tos {
                        let mut entry = [None; 5];
                        let mut all_d: Option<f64> = None;
                        if let Some(classes) = classes.as_object() {
                            for (cls, val) in classes {
                                if cls == "all" {
                                    // 車種共通エントリ（距離 d のみ）。車種別に
                                    // d が無い場合のフォールバックとして使う
                                    // （TS getPairFare と同一。料金は変えない）。
                                    all_d = opt_f(&val["d"]);
                                } else if let Some(vc) = VehicleClass::from_name(cls) {
                                    entry[vc.idx()] = Some(parse_pair_entry(val));
                                }
                            }
                        }
                        if let Some(d) = all_d {
                            for e in entry.iter_mut().flatten() {
                                if e.d.is_none() {
                                    e.d = Some(d);
                                }
                            }
                        }
                        index.entry(from.clone()).or_default().insert(to.clone(), entry);
                        list.push((to.clone(), entry));
                    }
                }
                outs.insert(from.clone(), list);
            }
        }
    }

    let graph = graph_data.as_ref().map(|g| Graph::new(g));

    let statics = build_statics(&fixed, graph.as_ref(), &nodes);
    let route_info = build_route_info(&nodes, &node_by_id, &fixed);
    Ok(Store {
        statics,
        meta: Meta {
            nodes,
            node_by_id,
            graph_data,
            fixed,
            data_version,
            matrix,
            fallback_allow,
            fallback_allow_base,
            route_positions_exact,
        },
        graph,
        pairs: PairTable { outs, index },
        route_info,
        proxy_weights: None,
    })
}

impl Store {
    /// 代理コスト重みを車種別に構築（fare.rs の proxyWeight と同一式）
    pub fn build_proxy_weights(&mut self) {
        if let Some(graph) = &self.graph {
            let mut all: [Vec<f64>; 5] = Default::default();
            for vc in VEHICLE_CLASSES {
                all[vc.idx()] = graph.weights_for(|e| crate::fare::proxy_edge_weight(e, vc));
            }
            self.proxy_weights = Some(all);
        }
    }
}


pub fn terminal_pair_nets(
    fixed: &FixedData,
    graph: &Graph,
) -> IndexMap<String, PairNetwork, crate::types::FxBuildHasher> {
    let mut out: IndexMap<String, PairNetwork, crate::types::FxBuildHasher> = IndexMap::default();
    let portal_list: &[FixedPortal] = fixed.portals.as_deref().unwrap_or(&[]);
    let mut portal_nodes: HashSet<&str> = HashSet::new();
    for p in portal_list {
        portal_nodes.insert(&p.a);
        portal_nodes.insert(&p.b);
    }
    if let Some(pair_networks) = &fixed.pair_networks {
        for (net, info) in pair_networks {
            let node_set: HashSet<&str> = info.nodes.iter().map(|s| s.as_str()).collect();
            let has_terminal = info.nodes.iter().any(|n| {
                if !graph.adj.contains_key(n) || !portal_nodes.contains(n.as_str()) {
                    return false;
                }
                portal_list.iter().any(|p| {
                    (p.a == *n && !node_set.contains(p.b.as_str()))
                        || (p.b == *n && !node_set.contains(p.a.as_str()))
                })
            });
            if has_terminal {
                out.insert(net.clone(), info.clone());
            }
        }
    }
    out
}

fn build_statics(fixed: &Option<FixedData>, graph: Option<&Graph>, nodes: &[NodeMeta]) -> Statics {
    // region_of（fare.ts composeRun/composeKvChain と同一規則・挿入順）
    let mut region_of: IndexMap<String, String, crate::types::FxBuildHasher> = IndexMap::default();
    if let Some(graph) = graph {
        let mut comp: IndexMap<String, usize> = IndexMap::new();
        let mut cid = 0usize;
        for start in graph.adj.keys() {
            if comp.contains_key(start) {
                continue;
            }
            let mut stack = vec![start.clone()];
            comp.insert(start.clone(), cid);
            while let Some(u) = stack.pop() {
                if let Some(entries) = graph.adj.get(&u) {
                    for e in entries {
                        if !comp.contains_key(&e.to) {
                            comp.insert(e.to.clone(), cid);
                            stack.push(e.to.clone());
                        }
                    }
                }
            }
            cid += 1;
        }
        for (node, c) in &comp {
            region_of.insert(node.clone(), format!("G:{c}"));
        }
    }
    if let Some(fixed) = fixed {
        for (node, net) in &fixed.node_network {
            region_of
                .entry(node.clone())
                .or_insert_with(|| format!("F:{net}"));
        }
        if let Some(pair_networks) = &fixed.pair_networks {
            for (net, info) in pair_networks {
                for node in &info.nodes {
                    region_of
                        .entry(node.clone())
                        .or_insert_with(|| format!("P:{net}"));
                }
            }
        }
    }
    // portal_adj
    let mut portal_adj: IndexMap<String, Vec<String>, crate::types::FxBuildHasher> = IndexMap::default();
    if let Some(fixed) = fixed {
        if let Some(portals) = &fixed.portals {
            for p in portals {
                portal_adj.entry(p.a.clone()).or_default().push(p.b.clone());
                portal_adj.entry(p.b.clone()).or_default().push(p.a.clone());
            }
        }
        if let Some(gateways) = &fixed.gateways {
            for gws in gateways.values() {
                for g in gws {
                    portal_adj
                        .entry(g.node.clone())
                        .or_default()
                        .push(g.graph_node.clone());
                    portal_adj
                        .entry(g.graph_node.clone())
                        .or_default()
                        .push(g.node.clone());
                }
            }
        }
    }
    let mut flat_members: IndexMap<String, Vec<String>, crate::types::FxBuildHasher> = IndexMap::default();
    if let Some(fixed) = fixed {
        for (node, net) in &fixed.node_network {
            flat_members.entry(net.clone()).or_default().push(node.clone());
        }
    }
    let mut net_node_sets: IndexMap<String, HashSet<String, FxBuildHasher>, FxBuildHasher> = IndexMap::default();
    if let Some(fixed) = fixed {
        if let Some(pair_networks) = &fixed.pair_networks {
            for (net, info) in pair_networks {
                net_node_sets.insert(net.clone(), info.nodes.iter().cloned().collect());
            }
        }
    }
    // 同一視成分
    let mut id_parent: IndexMap<String, String, crate::types::FxBuildHasher> = IndexMap::default();
    fn id_find(parent: &IndexMap<String, String, crate::types::FxBuildHasher>, x: &str) -> String {
        let mut r = x.to_string();
        while parent[&r] != r {
            r = parent[&r].clone();
        }
        r
    }
    {
        let id_union = |parent: &mut IndexMap<String, String, crate::types::FxBuildHasher>, a: &str, b: &str| {
            parent.entry(a.to_string()).or_insert_with(|| a.to_string());
            parent.entry(b.to_string()).or_insert_with(|| b.to_string());
            let ra = id_find(parent, a);
            let rb = id_find(parent, b);
            if ra != rb {
                parent.insert(ra, rb);
            }
        };
        for (u, peers) in &portal_adj {
            for v in peers {
                id_union(&mut id_parent, u, v);
            }
        }
        if let Some(g) = graph {
            for (u, lst) in &g.adj {
                for e in lst {
                    if &*e.route == "" && e.km == 0.0 {
                        id_union(&mut id_parent, u, &e.to);
                    }
                }
            }
        }
    }
    let mut identity_members: HashMap<String, Vec<String>, FxBuildHasher> = HashMap::default();
    {
        // TS identityMembers: idParent.keys() 順に root 一致を集める
        let mut by_root: HashMap<String, Vec<String>> = HashMap::new();
        for n in id_parent.keys() {
            by_root.entry(id_find(&id_parent, n)).or_default().push(n.clone());
        }
        for n in id_parent.keys() {
            let root = id_find(&id_parent, n);
            identity_members.insert(n.clone(), by_root[&root].clone());
        }
    }
    let terminal_nets = match (fixed, graph) {
        (Some(f), Some(g)) if f.pair_networks.is_some() => terminal_pair_nets(f, g),
        _ => IndexMap::default(),
    };
    let mut route_positions: HashMap<(String, String), Vec<(f64, f64, f64)>, FxBuildHasher> = HashMap::default();
    for n in nodes {
        if n.route.is_empty() {
            continue;
        }
        if let (Some(ord), Some(lat), Some(lon)) = (n.ord, n.lat, n.lon) {
            route_positions
                .entry((n.route.clone(), n.ord_group.clone().unwrap_or_default()))
                .or_default()
                .push((ord, lat, lon));
        }
    }
    for v in route_positions.values_mut() {
        v.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    }
    Statics {
        region_of,
        portal_adj,
        flat_members,
        net_node_sets,
        identity_members,
        terminal_nets,
        route_positions,
        id: {
            static NEXT_STATICS_ID: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(1);
            NEXT_STATICS_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        },
    }
}

impl Statics {
    pub fn identity_members_of(&self, x: &str) -> Vec<String> {
        match self.identity_members.get(x) {
            Some(m) => m.clone(),
            None => vec![x.to_string()],
        }
    }
    pub fn effective_node(&self, x: &str, net: &str) -> Option<String> {
        // スレッドローカルのオープンアドレス表でキャッシュ（ヒット時は確保なし）。
        // Statics ごとに id で区別し、別データでは表を作り直す。
        use std::cell::RefCell;
        use std::hash::Hasher;
        type Slot = Option<(String, String, Option<String>)>;
        thread_local! {
            static CACHE: RefCell<(u64, Vec<Slot>, usize)> =
                const { RefCell::new((0, Vec::new(), 0)) };
        }
        let hash_of = |x: &str, net: &str| -> u64 {
            let mut h = crate::types::FxHasher::default();
            h.write(x.as_bytes());
            h.write_u8(0);
            h.write(net.as_bytes());
            h.finish()
        };
        let hash = hash_of(x, net);
        let hit = CACHE.with(|c| {
            let (id, table, count) = &mut *c.borrow_mut();
            if *id != self.id {
                *id = self.id;
                table.clear();
                table.resize_with(1 << 15, || None);
                *count = 0;
            }
            if table.is_empty() {
                table.resize_with(1 << 15, || None);
            }
            let mask = table.len() - 1;
            let mut i = (hash as usize) & mask;
            loop {
                match &table[i] {
                    None => return None,
                    Some((kx, kn, v)) => {
                        if kx == x && kn == net {
                            return Some(v.clone());
                        }
                    }
                }
                i = (i + 1) & mask;
            }
        });
        if let Some(v) = hit {
            return v;
        }
        let result = (|| {
            let set = self.net_node_sets.get(net)?;
            let mut found: Option<String> = None;
            for m in self.identity_members_of(x) {
                if set.contains(&m) {
                    if let Some(f) = &found {
                        if f != &m {
                            return None;
                        }
                    }
                    found = Some(m);
                }
            }
            found
        })();
        CACHE.with(|c| {
            let (id, table, count) = &mut *c.borrow_mut();
            if *id != self.id {
                *id = self.id;
                table.clear();
                table.resize_with(1 << 15, || None);
                *count = 0;
            }
            if *count * 10 > table.len() * 7 {
                // 拡張して再配置
                let old = std::mem::replace(table, Vec::new());
                table.resize_with(old.len() * 2, || None);
                let mask = table.len() - 1;
                for slot in old.into_iter().flatten() {
                    let mut i = (hash_of(&slot.0, &slot.1) as usize) & mask;
                    while table[i].is_some() {
                        i = (i + 1) & mask;
                    }
                    table[i] = Some(slot);
                }
            }
            let mask = table.len() - 1;
            let mut i = (hash as usize) & mask;
            loop {
                match &table[i] {
                    None => {
                        table[i] = Some((x.to_string(), net.to_string(), result.clone()));
                        *count += 1;
                        break;
                    }
                    Some((kx, kn, _)) if kx == x && kn == net => break,
                    _ => {}
                }
                i = (i + 1) & mask;
            }
        });
        result
    }
}
