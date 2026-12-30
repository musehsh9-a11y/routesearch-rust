// graph.ts の移植（探索部のみ。DataStore/KV 読み込みは data.rs 側で
// 全データ常駐に置き換える。探索の同点規則・緩和条件・キャッシュ上限は同一）
use crate::types::{FxBuildHasher, GraphData, GraphNodeMeta, GraphPart, Step};
use indexmap::{IndexMap, IndexSet};
use std::sync::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::Arc as Rc;

#[derive(Clone, Debug)]
pub struct AdjEntry {
    pub to: String,
    pub parts: Vec<GraphPart>,
    pub km: f64,
    pub route: Rc<str>,
}

fn edge_key(u: &str, v: &str) -> String {
    if u < v {
        format!("{u}\0{v}")
    } else {
        format!("{v}\0{u}")
    }
}

/// candidate_paths の候補経路 (dist, path, p3_added)。
/// p3_added: P3 候補生成和集合で新たに入った候補（従来の最終候補
/// 集合に無かった経路）なら true。leg_fare の採用ゲート（fare.rs）が
/// 追加候補にだけ条件を課すための互換ルール用の目印。外す条件は
/// TS graph.ts CandidatePath / DECISION.md P3ゲート節と同一。
pub type CandidatePath = (f64, Vec<String>, bool);

pub struct Graph {
    pub adj: IndexMap<String, Vec<AdjEntry>, crate::types::FxBuildHasher>,
    pub node_meta: IndexMap<String, GraphNodeMeta, crate::types::FxBuildHasher>,
    /// ns 辺（有向、データ記載方向のまま）。adj には入れないが、
    /// 組み立て経路が ns 区間を通っていないかの物理検査に使う。
    /// ns 辺は生成側（KV 連鎖の leg 再探索・区間連結）から経路に
    /// 入り得るため、検査用に集合として保持する。
    ns_edges: HashMap<String, HashSet<String, FxBuildHasher>, FxBuildHasher>,
    restricted_edges: IndexSet<String>,
    restricted_edge_set: HashMap<String, HashSet<String, FxBuildHasher>, FxBuildHasher>,
    restricted_pairs: Vec<(String, String)>,
    transitions_allow: HashMap<String, HashSet<String, FxBuildHasher>, FxBuildHasher>,
    same_road_pairs: HashMap<String, HashSet<String, FxBuildHasher>, FxBuildHasher>,
    cluster_of: HashMap<String, String, FxBuildHasher>,
    /// 双子ノード（隣接集合・km・route・parts が完全一致する次数>=2 の
    /// ノード組。例: BANETSU-04/19、SANRIKU-05/06）の代表元への写像。
    /// leg_fare の候補 dedup 署名に使う（TS graph.ts twinCanonical 同一）。
    twin_canonical: HashMap<String, String, FxBuildHasher>,
    node_ids: Vec<String>,
    idx_of: HashMap<String, usize, FxBuildHasher>,
    adj_flat_to: Vec<u32>,
    adj_flat_km: Vec<f64>,
    rev_offsets: Vec<usize>,
    rev_to: Vec<u32>,
    rev_gi: Vec<u32>,
    graph_id: u64,
    adj_entry: Vec<Vec<AdjEntry>>,
    entry_offsets: Vec<usize>,
    entry_count: usize,
    edge_first: HashMap<usize, (usize, AdjEntry), FxBuildHasher>,
    candidate_cache: Mutex<IndexMap<String, Vec<CandidatePath>, FxBuildHasher>>,
    iwakuni_banned: Mutex<Option<Rc<HashSet<String>>>>,
    /// node_ids と同順の施設名（path_steps の Rc 確保回避用）。
    facility_rc: Vec<Rc<str>>,
    shortest_cache: Mutex<HashMap<String, HashMap<String, Option<(f64, Vec<String>)>, FxBuildHasher>, FxBuildHasher>>,
}

impl Graph {
    pub fn new(data: &GraphData) -> Graph {
        let mut restricted_edges = IndexSet::new();
        let mut restricted_pairs = Vec::new();
        for (e1, e2) in &data.restricted_pairs {
            let k1 = edge_key(&e1.0, &e1.1);
            let k2 = edge_key(&e2.0, &e2.1);
            restricted_edges.insert(k1.clone());
            restricted_edges.insert(k2.clone());
            restricted_pairs.push((k1, k2));
        }
        let mut restricted_edge_set: HashMap<String, HashSet<String, FxBuildHasher>, FxBuildHasher> =
            HashMap::default();
        for k in &restricted_edges {
            if let Some(sep) = k.find('\0') {
                restricted_edge_set
                    .entry(k[..sep].to_string())
                    .or_default()
                    .insert(k[sep + 1..].to_string());
            }
        }
        let mut transitions_allow: HashMap<String, HashSet<String, FxBuildHasher>, FxBuildHasher> = HashMap::default();
        for (member, pairs) in &data.transitions {
            transitions_allow.insert(
                member.clone(),
                pairs.iter().map(|(a, b)| format!("{a}\0{b}")).collect(),
            );
        }
        let mut same_road_pairs: HashMap<String, HashSet<String, FxBuildHasher>, FxBuildHasher> =
            HashMap::default();
        for (a, b) in &data.same_road_pairs {
            same_road_pairs
                .entry(a.clone())
                .or_default()
                .insert(b.clone());
        }

        let mut adj: IndexMap<String, Vec<AdjEntry>, crate::types::FxBuildHasher> = IndexMap::default();
        let push = |adj: &mut IndexMap<String, Vec<AdjEntry>, crate::types::FxBuildHasher>, from: &str, e: AdjEntry| {
            adj.entry(from.to_string()).or_default().push(e);
        };
        let mut ns_edges: HashMap<String, HashSet<String, FxBuildHasher>, FxBuildHasher> = HashMap::default();
        for e in &data.edges {
            if e.ns.map(|v| v != 0.0).unwrap_or(false) {
                ns_edges.entry(e.a.clone()).or_default().insert(e.b.clone());
                continue;
            }
            push(
                &mut adj,
                &e.a,
                AdjEntry {
                    to: e.b.clone(),
                    parts: e.parts.clone(),
                    km: e.km,
                    route: Rc::from(e.route.as_str()),
                },
            );
            let mut rev = e.parts.clone();
            rev.reverse();
            push(
                &mut adj,
                &e.b,
                AdjEntry {
                    to: e.a.clone(),
                    parts: rev,
                    km: e.km,
                    route: Rc::from(e.route.as_str()),
                },
            );
        }

        // 双子ノード検出（twin_canonical 参照）。ns 辺は adj に無いため、
        // 解除前は双子にならず、解除で双子化した組も自動で拾う。
        let twin_canonical = {
            let mut by_sig: HashMap<String, Vec<String>> = HashMap::new();
            for (n, entries) in &adj {
                if entries.len() < 2 {
                    continue;
                }
                let mut parts: Vec<String> = entries
                    .iter()
                    .map(|e| {
                        let ps: Vec<String> = e
                            .parts
                            .iter()
                            .map(|(km, cls, un)| {
                                format!("{}:{:?}:{}", km.to_bits(), cls, un)
                            })
                            .collect();
                        format!("{}\0{}\0{}\0{}", e.to, e.km.to_bits(), e.route, ps.join(","))
                    })
                    .collect();
                parts.sort();
                by_sig.entry(parts.join("\n")).or_default().push(n.clone());
            }
            let mut out: HashMap<String, String, FxBuildHasher> = HashMap::default();
            for group in by_sig.values() {
                if group.len() < 2 {
                    continue;
                }
                let mut g = group.clone();
                g.sort();
                for n in &g[1..] {
                    out.insert(n.clone(), g[0].clone());
                }
            }
            out
        };

        // 施設クラスタ（'' 0km リンクの連結成分）
        let cluster_of = {
            let mut parent: HashMap<String, String, FxBuildHasher> = HashMap::default();
            fn find(parent: &mut HashMap<String, String, FxBuildHasher>, x: &str) -> String {
                let mut r = x.to_string();
                while parent[&r] != r {
                    r = parent[&r].clone();
                }
                let mut y = x.to_string();
                while parent[&y] != y {
                    let n = parent[&y].clone();
                    parent.insert(y.clone(), r.clone());
                    y = n;
                }
                r
            }
            for n in adj.keys() {
                parent.insert(n.clone(), n.clone());
            }
            let keys: Vec<String> = adj.keys().cloned().collect();
            for u in &keys {
                let entries = adj[u].clone();
                for e in &entries {
                    if &*e.route == "" && e.km == 0.0 {
                        let ru = find(&mut parent, u);
                        let rv = find(&mut parent, &e.to);
                        if ru != rv {
                            parent.insert(ru, rv);
                        }
                    }
                }
            }
            let mut out: HashMap<String, String, FxBuildHasher> = HashMap::default();
            for n in adj.keys() {
                let r = find(&mut parent, n);
                out.insert(n.clone(), r);
            }
            out
        };

        // 整数インデックス構築
        let mut id_set: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        for id in data.nodes.keys() {
            if seen.insert(id.clone()) {
                id_set.push(id.clone());
            }
        }
        for id in adj.keys() {
            if seen.insert(id.clone()) {
                id_set.push(id.clone());
            }
        }
        id_set.sort();
        let node_ids = id_set;
        let idx_of: HashMap<String, usize, FxBuildHasher> = node_ids
            .iter()
            .enumerate()
            .map(|(i, id)| (id.clone(), i))
            .collect();
        let n = node_ids.len();
        let mut adj_flat_to: Vec<u32> = Vec::new();
        let mut adj_flat_km: Vec<f64> = Vec::new();
        let mut adj_entry: Vec<Vec<AdjEntry>> = Vec::with_capacity(n);
        let mut entry_offsets: Vec<usize> = Vec::with_capacity(n);
        let mut entry_count = 0usize;
        let mut edge_first: HashMap<usize, (usize, AdjEntry), FxBuildHasher> = HashMap::default();
        for u in 0..n {
            entry_offsets.push(entry_count);
            let entries: Vec<AdjEntry> = adj
                .get(&node_ids[u])
                .map(|v| v.as_slice())
                .unwrap_or(&[])
                .iter()
                .filter(|e| idx_of.contains_key(&e.to))
                .cloned()
                .collect();
            for e in &entries {
                let v = idx_of[&e.to];
                adj_flat_to.push(v as u32);
                adj_flat_km.push(e.km);
                let global_idx = entry_count;
                entry_count += 1;
                edge_first
                    .entry(u * n + v)
                    .or_insert_with(|| (global_idx, e.clone()));
            }
            adj_entry.push(entries);
        }

        // 逆向き CSR（宛先までの距離 h の計算用）
        let (rev_offsets, rev_to, rev_gi) = {
            let mut counts = vec![0usize; n + 1];
            for &to in &adj_flat_to {
                counts[to as usize + 1] += 1;
            }
            for i in 0..n {
                counts[i + 1] += counts[i];
            }
            let rev_offsets = counts.clone();
            let mut rev_to = vec![0u32; entry_count];
            let mut rev_gi = vec![0u32; entry_count];
            let mut cursor = counts;
            for u in 0..n {
                let start = entry_offsets[u];
                let end = if u + 1 < n { entry_offsets[u + 1] } else { entry_count };
                for gi in start..end {
                    let v = adj_flat_to[gi] as usize;
                    let pos = cursor[v];
                    cursor[v] += 1;
                    rev_to[pos] = u as u32;
                    rev_gi[pos] = gi as u32;
                }
            }
            (rev_offsets, rev_to, rev_gi)
        };
        static NEXT_GRAPH_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let graph_id = NEXT_GRAPH_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let facility_rc: Vec<Rc<str>> = node_ids
            .iter()
            .map(|id| {
                Rc::from(
                    data.nodes
                        .get(id)
                        .map(|m| m.name.as_str())
                        .unwrap_or(id.as_str()),
                )
            })
            .collect();
        Graph {
            adj,
            node_meta: data.nodes.clone(),
            ns_edges,
            restricted_edges,
            restricted_edge_set,
            restricted_pairs,
            transitions_allow,
            same_road_pairs,
            cluster_of,
            twin_canonical,
            node_ids,
            idx_of,
            adj_flat_to,
            adj_flat_km,
            rev_offsets,
            rev_to,
            rev_gi,
            graph_id,
            adj_entry,
            entry_offsets,
            entry_count,
            edge_first,
            candidate_cache: Mutex::new(IndexMap::default()),
            iwakuni_banned: Mutex::new(None),
            facility_rc,
            shortest_cache: Mutex::new(HashMap::default()),
        }
    }

    pub fn restricted_pairs_len(&self) -> usize {
        self.restricted_pairs.len()
    }

    /// グラフ実体の識別子。岩国辺を除いた変種グラフと通常グラフで
    /// 料金キャッシュを混ぜないためのキーに使う。
    pub fn graph_id(&self) -> u64 {
        self.graph_id
    }

    pub fn is_ns_edge(&self, u: &str, v: &str) -> bool {
        self.ns_edges.get(u).map(|s| s.contains(v)).unwrap_or(false)
    }

    /// 組み立て経路の物理検査（チェッカー physical_violations と
    /// 同一定義のうち経路自体で決まる4種）。違反があれば
    /// (違反が現れる位置, 種別) を返す。位置は経路 index で、
    /// 遷移 path[pos-1] -> path[pos] が違反箇所。
    /// - ns_edge: ns 区間を通る
    /// - immediate_uturn: A > B > A
    /// - repeated_node: ノード再訪（区間連結後の経路で判定）
    /// - restricted_pair: 通行不可の接続ペア（鶴岡JCT等）を両方使う
    ///   （2026-12-27追加。72fで新側物理違反138件が全件これだった）
    pub fn physical_violation(&self, path: &[String]) -> Option<(usize, &'static str)> {
        let mut seen: HashSet<&str, FxBuildHasher> =
            HashSet::with_capacity_and_hasher(path.len(), FxBuildHasher::default());
        if let Some(first) = path.first() {
            seen.insert(first.as_str());
        }
        for i in 1..path.len() {
            if self.is_ns_edge(&path[i - 1], &path[i]) {
                return Some((i, "ns_edge"));
            }
            if i >= 2 && path[i] == path[i - 2] {
                return Some((i, "immediate_uturn"));
            }
            if !seen.insert(path[i].as_str()) {
                return Some((i, "repeated_node"));
            }
        }
        if self.path_uses_restricted_pair(path) {
            // 違反位置は制限ペアの2本目が現れる遷移の終点 index。
            let mut used: Vec<String> = Vec::new();
            for i in 1..path.len() {
                if self.is_restricted_edge(&path[i - 1], &path[i]) {
                    let k = edge_key(&path[i - 1], &path[i]);
                    if !used.contains(&k) {
                        used.push(k);
                    }
                    if self
                        .restricted_pairs
                        .iter()
                        .any(|(k1, k2)| used.contains(k1) && used.contains(k2))
                    {
                        return Some((i, "restricted_pair"));
                    }
                }
            }
            return Some((path.len() - 1, "restricted_pair"));
        }
        None
    }

    /// 双子ノードを代表元に潰した候補署名（端点 a/b 自身は潰さない）
    pub fn twin_signature(&self, path: &[String], a: &str, b: &str) -> String {
        path.iter()
            .map(|n| {
                if n == a || n == b {
                    n.as_str()
                } else {
                    self.twin_canonical.get(n).map(|s| s.as_str()).unwrap_or(n.as_str())
                }
            })
            .collect::<Vec<_>>()
            .join("\0")
    }

    fn is_restricted_edge(&self, u: &str, v: &str) -> bool {
        let (lo, hi) = if u < v { (u, v) } else { (v, u) };
        self.restricted_edge_set
            .get(lo)
            .map(|s| s.contains(hi))
            .unwrap_or(false)
    }

    pub fn path_uses_restricted_pair(&self, path: &[String]) -> bool {
        if self.restricted_pairs.is_empty() {
            return false;
        }
        let mut used: Vec<String> = Vec::new();
        for w in path.windows(2) {
            if self.is_restricted_edge(&w[0], &w[1]) {
                let k = edge_key(&w[0], &w[1]);
                if !used.contains(&k) {
                    used.push(k);
                }
            }
        }
        self.restricted_pairs
            .iter()
            .any(|(k1, k2)| used.contains(k1) && used.contains(k2))
    }

    /// 助言的バリデータ（価格付けには未接続。移植のみ）
    #[allow(dead_code)]
    pub fn path_transition_violation(
        &self,
        path: &[String],
    ) -> Option<((String, String), (String, String))> {
        let norm = |r: &str| -> String {
            if r == "TWN_OKINAWA" {
                "OKINAWA".to_string()
            } else {
                r.to_string()
            }
        };
        let route_of = |n: &str| -> String {
            norm(
                self.node_meta
                    .get(n)
                    .map(|m| m.route.as_str())
                    .unwrap_or(""),
            )
        };
        let cluster_members = |n: &str| -> Vec<String> {
            match self.cluster_of.get(n) {
                None => vec![n.to_string()],
                Some(root) => self
                    .cluster_of
                    .iter()
                    .filter(|(_, r)| *r == root)
                    .map(|(m, _)| m.clone())
                    .collect(),
            }
        };
        for i in 1..path.len() {
            let ra = route_of(&path[i - 1]);
            let rb = route_of(&path[i]);
            if ra == rb || ra.is_empty() || rb.is_empty() {
                continue;
            }
            let (lo, hi) = if ra < rb { (&ra, &rb) } else { (&rb, &ra) };
            let pair = format!("{lo}\0{hi}");
            if self
                .same_road_pairs
                .get(lo.as_str())
                .map(|s| s.contains(hi.as_str()))
                .unwrap_or(false)
            {
                continue;
            }
            if ra.starts_with("SUPP") || rb.starts_with("SUPP") {
                continue;
            }
            let mut members = HashSet::new();
            for m in cluster_members(&path[i - 1]) {
                members.insert(m);
            }
            for m in cluster_members(&path[i]) {
                members.insert(m);
            }
            let mut known = false;
            let mut allowed = false;
            for m in &members {
                if let Some(s) = self.transitions_allow.get(m) {
                    known = true;
                    if s.contains(&pair) {
                        allowed = true;
                    }
                }
            }
            if known && !allowed {
                return Some(((path[i - 1].clone(), path[i].clone()), (ra, rb)));
            }
        }
        None
    }

    /// transitions 表で node において路線 r1 と r2 が直接交差
    /// （接続）するか。構造規則B（置換型）の条件4で使う。
    pub fn transition_routes_cross(&self, node: &str, r1: &str, r2: &str) -> bool {
        fn norm<'a>(r: &'a str) -> &'a str {
            if r == "TWN_OKINAWA" {
                "OKINAWA"
            } else {
                r
            }
        }
        let (r1, r2) = (norm(r1), norm(r2));
        match self.transitions_allow.get(node) {
            Some(s) => {
                s.contains(&format!("{r1}\0{r2}")) || s.contains(&format!("{r2}\0{r1}"))
            }
            None => false,
        }
    }

    pub fn facility_name(&self, node_id: &str) -> String {
        self.node_meta
            .get(node_id)
            .map(|m| m.name.clone())
            .unwrap_or_else(|| node_id.to_string())
    }

    fn edge(&self, u: &str, v: &str) -> Option<&AdjEntry> {
        let ui = *self.idx_of.get(u)?;
        let vi = *self.idx_of.get(v)?;
        self.edge_first.get(&(ui * self.node_ids.len() + vi)).map(|(_, e)| e)
    }

    /// weight 関数の辺重み配列（entry 順）。TS は関数実体ごとにメモ化するが、
    /// Rust では呼び出し側が車種ごとに1回構築して渡す（値は同一）。
    pub fn weights_for<F: Fn(&AdjEntry) -> f64>(&self, weight: F) -> Vec<f64> {
        let mut arr = vec![0.0; self.entry_count];
        for (u, entries) in self.adj_entry.iter().enumerate() {
            for (i, e) in entries.iter().enumerate() {
                arr[self.entry_offsets[u] + i] = weight(e);
            }
        }
        arr
    }


    /// 宛先 dst までの正確な距離 h（禁止なし、逆向き Dijkstra 全探索）。
    /// (graph_id, dst, 重みキー) でスレッドローカルにキャッシュする。
    fn dist_to(
        &self,
        dst: usize,
        weights: Option<&[f64]>,
        weight_key: Option<&str>,
    ) -> std::rc::Rc<Vec<f64>> {
        use std::cell::RefCell;
        thread_local! {
            static H_CACHE: RefCell<HashMap<(u64, usize, String), std::rc::Rc<Vec<f64>>, FxBuildHasher>> =
                RefCell::new(HashMap::default());
        }
        let cache_key = match (weights, weight_key) {
            (None, _) => Some((self.graph_id, dst, "km".to_string())),
            (Some(_), Some(wk)) => Some((self.graph_id, dst, wk.to_string())),
            (Some(_), None) => None,
        };
        if let Some(key) = &cache_key {
            if let Some(hit) = H_CACHE.with(|c| c.borrow().get(key).cloned()) {
                return hit;
            }
        }
        let n = self.node_ids.len();
        let mut dist = vec![f64::INFINITY; n];
        dist[dst] = 0.0;
        let mut heap: Vec<(f64, u32)> = vec![(0.0, dst as u32)];
        while !heap.is_empty() {
            let (d0, u32v) = heap[0];
            let u = u32v as usize;
            let last = heap.pop().unwrap();
            if !heap.is_empty() {
                heap[0] = last;
                let mut i = 0usize;
                loop {
                    let l = 2 * i + 1;
                    let r = l + 1;
                    let mut m = i;
                    if l < heap.len()
                        && (heap[l].0 < heap[m].0 || (heap[l].0 == heap[m].0 && heap[l].1 < heap[m].1))
                    {
                        m = l;
                    }
                    if r < heap.len()
                        && (heap[r].0 < heap[m].0 || (heap[r].0 == heap[m].0 && heap[r].1 < heap[m].1))
                    {
                        m = r;
                    }
                    if m == i {
                        break;
                    }
                    heap.swap(m, i);
                    i = m;
                }
            }
            if d0 > dist[u] {
                continue;
            }
            for pos in self.rev_offsets[u]..self.rev_offsets[u + 1] {
                let v = self.rev_to[pos] as usize;
                let gi = self.rev_gi[pos] as usize;
                let w = match weights {
                    Some(w) => w[gi],
                    None => self.adj_flat_km[gi],
                };
                let nd = d0 + w;
                if nd < dist[v] {
                    dist[v] = nd;
                    heap.push((nd, v as u32));
                    let mut j = heap.len() - 1;
                    while j > 0 {
                        let parent = (j - 1) >> 1;
                        if !(heap[j].0 < heap[parent].0
                            || (heap[j].0 == heap[parent].0 && heap[j].1 < heap[parent].1))
                        {
                            break;
                        }
                        heap.swap(j, parent);
                        j = parent;
                    }
                }
            }
        }
        let rc = std::rc::Rc::new(dist);
        if let Some(key) = cache_key {
            H_CACHE.with(|c| {
                let mut cache = c.borrow_mut();
                if cache.len() >= 4096 {
                    // 全消去せず半分だけ落とす（答え不変）
                    let mut n = 0usize;
                    cache.retain(|_, _| {
                        n += 1;
                        n % 2 == 0
                    });
                }
                cache.insert(key, rc.clone());
            });
        }
        rc
    }

    /// h に沿う貪欲歩行で実行可能経路を作り、そのコストを上限 ub として返す。
    /// 到達できなければ INFINITY（枝刈りなし）。

    fn greedy_ub_wrap(
        &self,
        src: usize,
        dst: usize,
        banned_nodes: &[usize],
        banned_edges: &[usize],
        weights: Option<&[f64]>,
        h: &[f64],
    ) -> f64 {
        let _t = std::time::Instant::now();
        let r = self.greedy_ub_timed(src, dst, banned_nodes, banned_edges, weights, h);
        crate::fare::stats::add(9, _t.elapsed().as_nanos());
        r
    }

    fn greedy_ub_timed(
        &self,
        src: usize,
        dst: usize,
        banned_nodes: &[usize],
        banned_edges: &[usize],
        weights: Option<&[f64]>,
        h: &[f64],
    ) -> f64 {
        use std::cell::RefCell;
        thread_local! {
            static VIS: RefCell<(Vec<i32>, i32)> = const { RefCell::new((Vec::new(), 0)) };
        }
        let n = self.node_ids.len();
        if h[src] == f64::INFINITY {
            return f64::INFINITY;
        }
        VIS.with(|cell| {
            let (vis, gen) = &mut *cell.borrow_mut();
            if vis.len() < n {
                vis.resize(n, 0);
                *gen = 0;
            }
            *gen += 1;
            if *gen == i32::MAX {
                vis.iter_mut().for_each(|x| *x = 0);
                *gen = 1;
            }
            let g = *gen;
            for &bn in banned_nodes {
                vis[bn] = g;
            }
            let mut x = src;
            vis[x] = g;
            let mut cost = 0.0f64;
            while x != dst {
                let start = self.entry_offsets[x];
                let end = if x + 1 < n {
                    self.entry_offsets[x + 1]
                } else {
                    self.entry_count
                };
                let mut best: Option<(f64, f64, usize)> = None;
                for gi in start..end {
                    let v = self.adj_flat_to[gi] as usize;
                    if vis[v] == g {
                        continue;
                    }
                    if banned_edges.contains(&(x * n + v)) {
                        continue;
                    }
                    let w = match weights {
                        Some(w) => w[gi],
                        None => self.adj_flat_km[gi],
                    };
                    let score = w + h[v];
                    if best.map(|(bs, _, _)| score < bs).unwrap_or(true) {
                        best = Some((score, w, v));
                    }
                }
                let (_, w, v) = match best {
                    Some(b) if b.0 < f64::INFINITY => b,
                    _ => return f64::INFINITY,
                };
                cost += w;
                x = v;
                vis[x] = g;
            }
            cost
        })
    }

    fn dijkstra_path_idx(
        &self,
        src: usize,
        dst: usize,
        banned_nodes: &[usize],
        banned_edges: &[usize],
        weights: Option<&[f64]>,
        prune: Option<(&[f64], f64)>,
    ) -> (f64, Option<Vec<usize>>) {
        let _t = std::time::Instant::now();
        let r = self.dijkstra_path_idx_inner(src, dst, banned_nodes, banned_edges, weights, prune);
        crate::fare::stats::add(8, _t.elapsed().as_nanos());
        r
    }

    fn dijkstra_path_idx_inner(
        &self,
        src: usize,
        dst: usize,
        banned_nodes: &[usize],
        banned_edges: &[usize],
        weights: Option<&[f64]>,
        prune: Option<(&[f64], f64)>,
    ) -> (f64, Option<Vec<usize>>) {
        // スクラッチはスレッドローカル再利用（TS の stamp 再利用と同等。
        // アルゴリズム・同点処理は不変で答えは同一）。
        struct Scratch {
            dist: Vec<f64>,
            prev: Vec<i32>,
            stamp: Vec<i32>,
            dist_stamp: Vec<i32>,
            edge_stamp: Vec<i32>,
            heap: Vec<(f64, u32)>,
            gen: i32,
            edge_gen: i32,
        }
        thread_local! {
            static SCRATCH: std::cell::RefCell<Scratch> = const {
                std::cell::RefCell::new(Scratch {
                    dist: Vec::new(),
                    prev: Vec::new(),
                    stamp: Vec::new(),
                    dist_stamp: Vec::new(),
                    edge_stamp: Vec::new(),
                    heap: Vec::new(),
                    gen: 0,
                    edge_gen: 0,
                })
            };
        }
        let n = self.node_ids.len();
        SCRATCH.with(|cell| {
            let mut sc = cell.borrow_mut();
            if sc.dist.len() < n {
                sc.dist.resize(n, f64::INFINITY);
                sc.prev.resize(n, -1);
                sc.stamp.resize(n, 0);
                sc.dist_stamp.resize(n, 0);
                sc.gen = 0;
            }
            if sc.edge_stamp.len() < self.entry_count {
                sc.edge_stamp.resize(self.entry_count, 0);
                sc.edge_gen = 0;
            }
            sc.gen += 1;
            if sc.gen == i32::MAX {
                sc.stamp.iter_mut().for_each(|x| *x = 0);
                sc.dist_stamp.iter_mut().for_each(|x| *x = 0);
                sc.gen = 1;
            }
            sc.edge_gen += 1;
            if sc.edge_gen == i32::MAX {
                sc.edge_stamp.iter_mut().for_each(|x| *x = 0);
                sc.edge_gen = 1;
            }
            let gen = sc.gen;
            let edge_gen = sc.edge_gen;
            for &bn in banned_nodes {
                sc.stamp[bn] = gen;
            }
            // 禁止辺はペアキー u*n+v。該当する全隣接エントリに印を付ける
            // （緩和時の判定はエントリ単位で等価。n*n の stamp 配列を避ける）
            for &be in banned_edges {
                let (u, v) = (be / n, be % n);
                if u < n {
                    let start = self.entry_offsets[u];
                    let end = if u + 1 < n {
                        self.entry_offsets[u + 1]
                    } else {
                        self.entry_count
                    };
                    for gi in start..end {
                        if self.adj_flat_to[gi] as usize == v {
                            sc.edge_stamp[gi] = edge_gen;
                        }
                    }
                }
            }
            // dist/prev は dist_stamp で有効判定し、毎回の全消去をしない
            sc.dist[src] = 0.0;
            sc.prev[src] = -1;
            sc.dist_stamp[src] = gen;
            sc.heap.clear();
            sc.heap.push((0.0, src as u32));
            let Scratch {
                dist,
                prev,
                stamp,
                dist_stamp,
                edge_stamp,
                heap,
                ..
            } = &mut *sc;
            // ヒープ同点規則は従来どおり (dist, node) 辞書順
            #[inline]
            fn less(a: (f64, u32), b: (f64, u32)) -> bool {
                a.0 < b.0 || (a.0 == b.0 && a.1 < b.1)
            }
            while !heap.is_empty() {
                let (d0, u32v) = heap[0];
                let u = u32v as usize;
                let last = heap.pop().unwrap();
                if !heap.is_empty() {
                    heap[0] = last;
                    let mut i = 0usize;
                    loop {
                        let l = 2 * i + 1;
                        let r = l + 1;
                        let mut m = i;
                        if l < heap.len() && less(heap[l], heap[m]) {
                            m = l;
                        }
                        if r < heap.len() && less(heap[r], heap[m]) {
                            m = r;
                        }
                        if m == i {
                            break;
                        }
                        heap.swap(m, i);
                        i = m;
                    }
                }
                if d0 > dist[u] {
                    continue;
                }
                if u == dst {
                    break;
                }
                let start = self.entry_offsets[u];
                let end = if u + 1 < n {
                    self.entry_offsets[u + 1]
                } else {
                    self.entry_count
                };
                for gi in start..end {
                    let v = self.adj_flat_to[gi] as usize;
                    if stamp[v] == gen {
                        continue;
                    }
                    if edge_stamp[gi] == edge_gen {
                        continue;
                    }
                    let w = match weights {
                        Some(w) => w[gi],
                        None => self.adj_flat_km[gi],
                    };
                    let nd = d0 + w;
                    // 枝刈り: h は宛先までの正確な距離、ub は実行可能経路のコスト。
                    // nd + h(v) > ub の緩和は最適経路の prev 鎖に乗り得ないため
                    // 捨てても dist/prev/経路は不変（マージン 1e-6 は浮動小数点誤差用）
                    if let Some((h, ub)) = prune {
                        if nd + h[v] > ub + 1e-6 {
                            continue;
                        }
                    }
                    let cur = if dist_stamp[v] == gen {
                        dist[v]
                    } else {
                        f64::INFINITY
                    };
                    if nd < cur - 1e-9 {
                        dist[v] = nd;
                        dist_stamp[v] = gen;
                        prev[v] = u as i32;
                        heap.push((nd, v as u32));
                        let mut j = heap.len() - 1;
                        while j > 0 {
                            let parent = (j - 1) >> 1;
                            if !less(heap[j], heap[parent]) {
                                break;
                            }
                            heap.swap(j, parent);
                            j = parent;
                        }
                    }
                }
            }
            if dist_stamp[dst] != gen {
                return (f64::INFINITY, None);
            }
            let mut path = vec![dst];
            while *path.last().unwrap() != src {
                let pr = prev[*path.last().unwrap()];
                if pr < 0 {
                    return (f64::INFINITY, None);
                }
                path.push(pr as usize);
            }
            path.reverse();
            (dist[dst], Some(path))
        })
    }

    fn dijkstra_path(
        &self,
        src: &str,
        dst: &str,
        banned_nodes: &HashSet<String>,
        banned_edges: &HashSet<String>,
        weights: Option<&[f64]>,
    ) -> (f64, Option<Vec<String>>) {
        let (si, di) = match (self.idx_of.get(src), self.idx_of.get(dst)) {
            (Some(&si), Some(&di)) => (si, di),
            _ => return (f64::INFINITY, None),
        };
        let n = self.node_ids.len();
        let mut bn: Vec<usize> = Vec::new();
        for node in banned_nodes {
            if let Some(&i) = self.idx_of.get(node) {
                bn.push(i);
            }
        }
        let mut be: Vec<usize> = Vec::new();
        for k in banned_edges {
            if let Some(sep) = k.find('\0') {
                let u = self.idx_of.get(&k[..sep]);
                let v = self.idx_of.get(&k[sep + 1..]);
                if let (Some(&u), Some(&v)) = (u, v) {
                    be.push(u * n + v);
                }
            }
        }
        let (dist, path) = self.dijkstra_path_idx(si, di, &bn, &be, weights, None);
        (
            dist,
            path.map(|p| p.iter().map(|&i| self.node_ids[i].clone()).collect()),
        )
    }

    pub fn path_distance(&self, path: &[String]) -> f64 {
        let mut d = 0.0;
        for w in path.windows(2) {
            if let Some(e) = self.edge(&w[0], &w[1]) {
                d += e.km;
            }
        }
        d
    }

    /// Yen 法 k 短路。weights 指定時は重み順（dist も重み合計）。
    pub fn k_shortest(
        &self,
        a: &str,
        b: &str,
        k: usize,
        weights: Option<&[f64]>,
        h: Option<&[f64]>,
    ) -> Vec<(f64, Vec<String>)> {
        self.k_shortest_banned(a, b, k, weights, h, &[])
    }

    /// P3: 禁止辺（edge_key 形式、無向として両方向を禁止）付き Yen 法。
    /// candidate_paths の制限辺禁止生成の和集合で使う。
    pub fn k_shortest_banned(
        &self,
        a: &str,
        b: &str,
        k: usize,
        weights: Option<&[f64]>,
        h: Option<&[f64]>,
        banned_edge_keys: &[&str],
    ) -> Vec<(f64, Vec<String>)> {
        let (ai, bi) = match (self.idx_of.get(a), self.idx_of.get(b)) {
            (Some(&ai), Some(&bi)) => (ai, bi),
            _ => return Vec::new(),
        };
        let n = self.node_ids.len();
        let mut base_banned: Vec<usize> = Vec::new();
        for key in banned_edge_keys {
            if let Some(sep) = key.find('\0') {
                let u = self.idx_of.get(&key[..sep]);
                let v = self.idx_of.get(&key[sep + 1..]);
                if let (Some(&u), Some(&v)) = (u, v) {
                    base_banned.push(u * n + v);
                    base_banned.push(v * n + u);
                }
            }
        }
        let first_prune = h.map(|h| {
            (
                h,
                self.greedy_ub_wrap(ai, bi, &[], &base_banned, weights, h),
            )
        });
        let (first_dist, first_path) =
            self.dijkstra_path_idx(ai, bi, &[], &base_banned, weights, first_prune);
        let first_path = match first_path {
            Some(p) => p,
            None => return Vec::new(),
        };
        let path_cost = |path: &[usize]| -> f64 {
            let mut d = 0.0;
            for w in path.windows(2) {
                if let Some((gidx, e)) = self.edge_first.get(&(w[0] * n + w[1])) {
                    d += match weights {
                        Some(ws) => ws[*gidx],
                        None => e.km,
                    };
                }
            }
            d
        };
        let mut results: Vec<(f64, Vec<usize>)> = vec![(first_dist, first_path.clone())];
        let mut candidates: Vec<(f64, Vec<usize>, usize)> = Vec::new();
        let mut lawler_start = 0usize;
        let mut seen: HashSet<Vec<usize>> = HashSet::new();
        seen.insert(first_path);
        for _ in 0..k.saturating_sub(1) {
            let prev_path = results.last().unwrap().1.clone();
            for i in lawler_start..prev_path.len().saturating_sub(1) {
                let root = &prev_path[..i + 1];
                let mut banned_edges: Vec<usize> = base_banned.clone();
                for (_, rp) in &results {
                    if rp.len() > i && &rp[..i + 1] == root {
                        banned_edges.push(rp[i] * n + rp[i + 1]);
                        banned_edges.push(rp[i + 1] * n + rp[i]);
                    }
                }
                let banned_nodes: &[usize] = &root[..root.len() - 1];
                let spur_node = *root.last().unwrap();
                let spur_prune = h.map(|h| {
                    (
                        h,
                        self.greedy_ub_wrap(spur_node, bi, banned_nodes, &banned_edges, weights, h),
                    )
                });
                let (_, spur) = self.dijkstra_path_idx(
                    spur_node,
                    bi,
                    banned_nodes,
                    &banned_edges,
                    weights,
                    spur_prune,
                );
                let spur = match spur {
                    Some(s) => s,
                    None => continue,
                };
                let mut total: Vec<usize> = root[..root.len() - 1].to_vec();
                total.extend_from_slice(&spur);
                if seen.contains(&total) {
                    continue;
                }
                seen.insert(total.clone());
                let cost = path_cost(&total);
                candidates.push((cost, total, i));
            }
            if candidates.is_empty() {
                break;
            }
            let mut best_idx = 0usize;
            for j in 1..candidates.len() {
                let c = &candidates[j];
                let best = &candidates[best_idx];
                let less = if c.0 != best.0 {
                    c.0 < best.0
                } else {
                    let m = c.1.len().min(best.1.len());
                    let mut l = c.1.len() < best.1.len();
                    for t in 0..m {
                        if c.1[t] != best.1[t] {
                            l = c.1[t] < best.1[t];
                            break;
                        }
                    }
                    l
                };
                if less {
                    best_idx = j;
                }
            }
            let best = candidates.remove(best_idx);
            // Lawler改良（6844d73）: 次の spur 探索を採用候補の
            // 分岐位置から始める。フラグ lawler OFF時は古典的
            // Yen（毎回先頭から）に戻る。
            if crate::flags::flags().lawler {
                lawler_start = best.2;
            }
            results.push((best.0, best.1));
        }
        results
            .into_iter()
            .map(|(dist, p)| {
                (
                    dist,
                    p.iter().map(|&i| self.node_ids[i].clone()).collect(),
                )
            })
            .collect()
    }

    pub fn candidate_paths(
        &self,
        a: &str,
        b: &str,
        k: usize,
        max_ratio: f64,
        weights: Option<&[f64]>,
        weight_key: Option<&str>,
    ) -> Vec<CandidatePath> {
        self.candidate_paths_banned(a, b, k, max_ratio, weights, weight_key, &[])
    }

    /// ETC16: 禁止辺（edge_key 形式、無向）を除いた候補生成（TS
    /// candidatePaths bannedEdgeKeys 同一意味論）。
    pub fn candidate_paths_banned(
        &self,
        a: &str,
        b: &str,
        k: usize,
        max_ratio: f64,
        weights: Option<&[f64]>,
        weight_key: Option<&str>,
        banned_edge_keys: &[String],
    ) -> Vec<CandidatePath> {
        let banned_tag = if banned_edge_keys.is_empty() {
            String::new()
        } else {
            let mut sorted: Vec<&String> = banned_edge_keys.iter().collect();
            sorted.sort();
            format!(
                "\0banned:{}",
                sorted.iter().map(|x| x.as_str()).collect::<Vec<_>>().join(",")
            )
        };
        let cache_key: Option<String> = if weights.is_none() {
            Some(format!("{a}\0{b}\0{k}\0{}\0km{banned_tag}", js_num(max_ratio)))
        } else if let Some(wk) = weight_key {
            Some(format!("{a}\0{b}\0{k}\0{}\0{wk}{banned_tag}", js_num(max_ratio)))
        } else {
            None
        };
        if let Some(key) = &cache_key {
            if let Some(hit) = self.candidate_cache.lock().unwrap().get(key) {
                return hit.clone();
            }
        }
        let result = self.candidate_paths_inner(a, b, k, max_ratio, weights, weight_key, banned_edge_keys);
        if let Some(key) = cache_key {
            let mut cache = self.candidate_cache.lock().unwrap();
            if cache.len() >= 60000 {
                let mut n = 0usize;
                cache.retain(|_, _| {
                    n += 1;
                    n % 2 == 0
                });
            }
            cache.insert(key, result.clone());
        }
        result
    }

    /// ETC16: 禁止辺（無向 edge_key）を除いた制限準拠最短路。
    fn compliant_shortest_banned(
        &self,
        a: &str,
        b: &str,
        banned_edge_keys: &[String],
    ) -> Option<(f64, Vec<String>)> {
        if banned_edge_keys.is_empty() {
            return self.shortest_path(a, b);
        }
        let mut directed: HashSet<String> = HashSet::new();
        for key in banned_edge_keys {
            if let Some(sep) = key.find('\0') {
                directed.insert(key.clone());
                directed.insert(format!("{}\0{}", &key[sep + 1..], &key[..sep]));
            }
        }
        self.shortest_path_banned_edges_compliant(a, b, &directed)
    }

    fn candidate_paths_inner(
        &self,
        a: &str,
        b: &str,
        k: usize,
        max_ratio: f64,
        weights: Option<&[f64]>,
        weight_key: Option<&str>,
        banned_edge_keys: &[String],
    ) -> Vec<CandidatePath> {
        let banned_refs: Vec<&str> = banned_edge_keys.iter().map(|x| x.as_str()).collect();
        let h = self
            .idx_of
            .get(b)
            .map(|&bi| self.dist_to(bi, weights, weight_key));
        let mut paths = self.k_shortest_banned(a, b, k, weights, h.as_ref().map(|rc| rc.as_slice()), &banned_refs);
        if paths.is_empty() {
            return Vec::new();
        }
        let dmin_unrestricted = paths[0].0;
        if !self.restricted_pairs.is_empty()
            && paths.iter().any(|(_, p)| self.path_uses_restricted_pair(p))
        {
            let raw40 = self.k_shortest_banned(a, b, 40, weights, h.as_ref().map(|rc| rc.as_slice()), &banned_refs);
            paths = raw40
                .iter()
                .filter(|(_, p)| !self.path_uses_restricted_pair(p))
                .cloned()
                .collect();
            // P3: 補充後も準拠候補が k 本未満の場合に限り、関与する
            // 制限ペアの片方の辺を禁止した生成を和集合する（TS graph.ts
            // candidatePathsInner と同一意味論）。候補が足りている
            // ペアでは発動せず回答は不変。戻り値は従来の最終候補集合の
            // 上位集合になるよう構成する。
            // P4b（千葉東本線辺+restricted pair）とセットで有効化。
            // detour_compare フラグ下でのみ発動し、既存挙動は不変。
            if crate::flags::flags().detour_compare && paths.len() < k {
                let involved: Vec<&(String, String)> = self
                    .restricted_pairs
                    .iter()
                    .filter(|(k1, k2)| {
                        raw40.iter().any(|(_, p)| {
                            let mut u1 = false;
                            let mut u2 = false;
                            for w in p.windows(2) {
                                let ek = edge_key(&w[0], &w[1]);
                                if ek == *k1 {
                                    u1 = true;
                                } else if ek == *k2 {
                                    u2 = true;
                                }
                            }
                            u1 && u2
                        })
                    })
                    .collect();
                if !involved.is_empty() && involved.len() <= 4 {
                    let mut pool: Vec<(f64, Vec<String>)> = Vec::new();
                    let mut pool_seen: HashSet<Vec<String>> = HashSet::new();
                    for p in &paths {
                        if pool_seen.insert(p.1.clone()) {
                            pool.push(p.clone());
                        }
                    }
                    let mut old_final: Vec<(f64, Vec<String>)> = Vec::new();
                    if !paths.is_empty() {
                        let d0 = paths[0].0;
                        old_final = paths
                            .iter()
                            .filter(|(d, _)| *d <= max_ratio * d0 + 1e-9)
                            .take(k)
                            .cloned()
                            .collect();
                    } else if weights.is_none() {
                        // 準拠最短路は倍率枠外でも pool に入れる（FIX62
                        // フォールバック料金を上回らない保証。TS 同一）。
                        if let Some(sp) = self.compliant_shortest_banned(a, b, banned_edge_keys) {
                            if pool_seen.insert(sp.1.clone()) {
                                pool.push(sp.clone());
                            }
                            if sp.0 <= max_ratio * dmin_unrestricted + 1e-9 {
                                old_final = vec![sp];
                            }
                        }
                    }
                    for (k1, k2) in &involved {
                        for banned in [k1.as_str(), k2.as_str()] {
                            let mut gen_banned: Vec<&str> = banned_refs.clone();
                            gen_banned.push(banned);
                            let gen = self.k_shortest_banned(
                                a,
                                b,
                                k,
                                weights,
                                h.as_ref().map(|rc| rc.as_slice()),
                                &gen_banned,
                            );
                            for p in gen {
                                if self.path_uses_restricted_pair(&p.1) {
                                    continue;
                                }
                                if pool_seen.insert(p.1.clone()) {
                                    pool.push(p);
                                }
                            }
                        }
                    }
                    if !pool.is_empty() {
                        pool.sort_by(|x, y| {
                            x.0.partial_cmp(&y.0)
                                .unwrap_or(std::cmp::Ordering::Equal)
                                .then_with(|| x.1.cmp(&y.1))
                        });
                        let dmin = pool[0].0;
                        let mut result: Vec<(f64, Vec<String>)> = pool
                            .into_iter()
                            .filter(|(d, _)| *d <= max_ratio * dmin + 1e-9)
                            .take(k)
                            .collect();
                        let old_keys: HashSet<Vec<String>> =
                            old_final.iter().map(|p| p.1.clone()).collect();
                        for p in old_final {
                            if !result.iter().any(|r| r.1 == p.1) {
                                result.push(p);
                            }
                        }
                        result.sort_by(|x, y| {
                            x.0.partial_cmp(&y.0)
                                .unwrap_or(std::cmp::Ordering::Equal)
                                .then_with(|| x.1.cmp(&y.1))
                        });
                        // P3ゲート用目印: 従来の最終候補（old_final）に
                        // 無い経路は追加候補（TS 同一）。
                        return result
                            .into_iter()
                            .map(|(d, p)| {
                                let added = !old_keys.contains(&p);
                                (d, p, added)
                            })
                            .collect();
                    }
                }
            }
            if paths.is_empty() {
                if weights.is_some() {
                    return Vec::new();
                }
                let sp = match self.compliant_shortest_banned(a, b, banned_edge_keys) {
                    Some(sp) => sp,
                    None => return Vec::new(),
                };
                if sp.0 > max_ratio * dmin_unrestricted + 1e-9 {
                    return Vec::new();
                }
                return vec![(sp.0, sp.1, false)];
            }
            let dmin = paths[0].0;
            return paths
                .into_iter()
                .filter(|(d, _)| *d <= max_ratio * dmin + 1e-9)
                .take(k)
                .map(|(d, p)| (d, p, false))
                .collect();
        }
        let dmin = paths[0].0;
        paths
            .into_iter()
            .filter(|(d, _)| *d <= max_ratio * dmin + 1e-9)
            .map(|(d, p)| (d, p, false))
            .collect()
    }

    pub fn path_steps(&self, path: &[String]) -> Vec<Step> {
        // 施設名は事前構築した Rc<str> の clone（確保なし）で共有する。
        // 従来は part ごとに facility_name の String 複製＋Rc 確保×2。
        let mut steps = Vec::with_capacity(path.len());
        let n = self.node_ids.len();
        for w in path.windows(2) {
            let (ui, vi) = match (self.idx_of.get(&w[0]), self.idx_of.get(&w[1])) {
                (Some(&ui), Some(&vi)) => (ui, vi),
                _ => continue,
            };
            let e = match self.edge_first.get(&(ui * n + vi)) {
                Some((_, e)) => e,
                None => continue,
            };
            let from_fac = &self.facility_rc[ui];
            let to_fac = &self.facility_rc[vi];
            for (km, cls, _) in &e.parts {
                steps.push(Step {
                    km: *km,
                    cls: *cls,
                    route: e.route.clone(),
                    from_fac: from_fac.clone(),
                    to_fac: to_fac.clone(),
                });
            }
        }
        steps
    }

    pub fn path_hops(&self, path: &[String]) -> Vec<Hop> {
        let mut hops = Vec::new();
        for w in path.windows(2) {
            let (u, v) = (&w[0], &w[1]);
            let e = match self.edge(u, v) {
                Some(e) => e,
                None => continue,
            };
            hops.push(Hop {
                from: u.clone(),
                to: v.clone(),
                route: e.route.clone(),
                segs: e
                    .parts
                    .iter()
                    .map(|(km, cls, _)| crate::types::Segment {
                        km: *km,
                        cls: *cls,
                        route: Some(e.route.clone()),
                    })
                    .collect(),
            });
        }
        hops
    }

    pub fn shortest_path(&self, a: &str, b: &str) -> Option<(f64, Vec<String>)> {
        if let Some(hit) = self
            .shortest_cache
            .lock()
            .unwrap()
            .get(a)
            .and_then(|tos| tos.get(b))
        {
            return hit.clone();
        }
        let (dist, path) = self.dijkstra_path(a, b, &HashSet::new(), &HashSet::new(), None);
        let result = match path {
            None => None,
            Some(p) => {
                if !self.path_uses_restricted_pair(&p) {
                    Some((dist, p))
                } else {
                    self.dijkstra_path_restricted(a, b)
                }
            }
        };
        {
            let mut cache = self.shortest_cache.lock().unwrap();
            if cache.len() >= 4096 {
                let mut n = 0usize;
                cache.retain(|_, _| {
                    n += 1;
                    n % 2 == 0
                });
            }
            cache
                .entry(a.to_string())
                .or_default()
                .insert(b.to_string(), result.clone());
        }
        result
    }

    /// FIX69: 指定辺（`u\0v` 形式）を禁止した最短路。端点方向に反する
    /// 最初/最後の辺を避けた代替経路を探す用途。結果が方向制約ペアに
    /// 触れる場合は None。
    pub fn shortest_path_banned_edges(
        &self,
        a: &str,
        b: &str,
        banned_edges: &HashSet<String>,
    ) -> Option<(f64, Vec<String>)> {
        let (dist, path) = self.dijkstra_path(a, b, &HashSet::new(), banned_edges, None);
        let path = path?;
        if self.path_uses_restricted_pair(&path) {
            return None;
        }
        Some((dist, path))
    }

    /// P4a対処段階3: 指定辺を禁止し、かつ方向制約ペアに触れない最短路
    /// （TS graph.ts shortestPathBannedEdgesCompliant 同一）。
    pub fn shortest_path_banned_edges_compliant(
        &self,
        a: &str,
        b: &str,
        banned_edges: &HashSet<String>,
    ) -> Option<(f64, Vec<String>)> {
        let (dist, path) = self.dijkstra_path(a, b, &HashSet::new(), banned_edges, None);
        let path = path?;
        if !self.path_uses_restricted_pair(&path) {
            return Some((dist, path));
        }
        self.dijkstra_path_restricted_banned(a, b, banned_edges)
    }

    /// 岩国区間と重なるホップ（有向辺 `u\0v`）の集合（キャッシュ）。
    pub fn iwakuni_banned_edges(&self) -> Rc<HashSet<String>> {
        if let Some(hit) = self.iwakuni_banned.lock().unwrap().as_ref() {
            return hit.clone();
        }
        let mut banned = HashSet::new();
        for (u, entries) in &self.adj {
            for e in entries {
                let steps = self.path_steps(&[u.clone(), e.to.clone()]);
                if crate::fixed::iwakuni_split(&steps).is_some() {
                    banned.insert(format!("{u}\0{}", e.to));
                }
            }
        }
        let banned = Rc::new(banned);
        *self.iwakuni_banned.lock().unwrap() = Some(banned.clone());
        banned
    }

    /// 経路の隣接ホップに岩国辺が含まれるか（集合をクローンしない）。
    pub fn path_uses_iwakuni_banned_edge(&self, path: &[String]) -> bool {
        if self.iwakuni_banned.lock().unwrap().is_none() {
            let _ = self.iwakuni_banned_edges();
        }
        let banned = self.iwakuni_banned.lock().unwrap();
        let banned = banned.as_ref().unwrap();
        path.windows(2)
            .any(|w| banned.contains(&format!("{}\0{}", w[0], w[1])))
    }

    fn dijkstra_path_restricted(&self, a: &str, b: &str) -> Option<(f64, Vec<String>)> {
        self.dijkstra_path_restricted_banned(a, b, &HashSet::new())
    }

    fn dijkstra_path_restricted_banned(
        &self,
        a: &str,
        b: &str,
        banned_edges: &HashSet<String>,
    ) -> Option<(f64, Vec<String>)> {
        let mut edge_index: IndexMap<String, usize> = IndexMap::new();
        for k in &self.restricted_edges {
            let i = edge_index.len();
            edge_index.insert(k.clone(), i);
        }
        let pair_masks: Vec<i64> = self
            .restricted_pairs
            .iter()
            .map(|(k1, k2)| (1i64 << edge_index[k1]) | (1i64 << edge_index[k2]))
            .collect();
        let completes = |mask: i64| pair_masks.iter().any(|pm| (mask & pm) == *pm);
        #[derive(Clone, PartialEq, Eq, Hash)]
        struct State {
            node: String,
            mask: i64,
        }
        let mut dist: HashMap<(String, i64), f64> = HashMap::new();
        let mut prev: HashMap<(String, i64), State> = HashMap::new();
        let start = State {
            node: a.to_string(),
            mask: 0,
        };
        dist.insert((start.node.clone(), 0), 0.0);
        let mut pq: Vec<(f64, State)> = vec![(0.0, start)];
        let mut goal: Option<State> = None;
        while !pq.is_empty() {
            let mut bi = 0usize;
            for i in 1..pq.len() {
                if pq[i].0 < pq[bi].0 {
                    bi = i;
                }
            }
            let (d0, s) = pq.remove(bi);
            if d0 > *dist.get(&(s.node.clone(), s.mask)).unwrap_or(&f64::INFINITY) {
                continue;
            }
            if s.node == b {
                goal = Some(s);
                break;
            }
            if let Some(entries) = self.adj.get(&s.node) {
                for e in entries.clone() {
                    if banned_edges.contains(&format!("{}\0{}", s.node, e.to)) {
                        continue;
                    }
                    let k = edge_key(&s.node, &e.to);
                    let nmask = match edge_index.get(&k) {
                        Some(&idx) => s.mask | (1i64 << idx),
                        None => s.mask,
                    };
                    if completes(nmask) {
                        continue;
                    }
                    let ns = State {
                        node: e.to.clone(),
                        mask: nmask,
                    };
                    let nd = d0 + e.km;
                    let key = (ns.node.clone(), ns.mask);
                    if nd < *dist.get(&key).unwrap_or(&f64::INFINITY) - 1e-9 {
                        dist.insert(key.clone(), nd);
                        prev.insert(key, s.clone());
                        pq.push((nd, ns));
                    }
                }
            }
        }
        let goal = goal?;
        let goal_dist = dist[&(goal.node.clone(), goal.mask)];
        let mut path = vec![goal.node.clone()];
        let mut cur = goal;
        while cur.node != a || cur.mask != 0 {
            let p = prev.get(&(cur.node.clone(), cur.mask))?.clone();
            path.push(p.node.clone());
            cur = p;
        }
        path.reverse();
        Some((goal_dist, path))
    }
}

pub struct Hop {
    pub from: String,
    pub to: String,
    pub route: Rc<str>,
    pub segs: Vec<crate::types::Segment>,
}

fn js_num(x: f64) -> String {
    crate::types::js_num_str(x)
}
