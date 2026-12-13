// graph.ts の移植（探索部のみ。DataStore/KV 読み込みは data.rs 側で
// 全データ常駐に置き換える。探索の同点規則・緩和条件・キャッシュ上限は同一）
use crate::types::{GraphData, GraphNodeMeta, GraphPart, Step};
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

pub struct Graph {
    pub adj: IndexMap<String, Vec<AdjEntry>>,
    pub node_meta: IndexMap<String, GraphNodeMeta>,
    restricted_edges: IndexSet<String>,
    restricted_pairs: Vec<(String, String)>,
    transitions_allow: HashMap<String, HashSet<String>>,
    same_road_pairs: HashSet<String>,
    cluster_of: HashMap<String, String>,
    node_ids: Vec<String>,
    idx_of: HashMap<String, usize>,
    adj_to: Vec<Vec<usize>>,
    adj_km: Vec<Vec<f64>>,
    adj_entry: Vec<Vec<AdjEntry>>,
    entry_offsets: Vec<usize>,
    entry_count: usize,
    edge_first: HashMap<usize, (usize, AdjEntry)>,
    candidate_cache: Mutex<IndexMap<String, Vec<(f64, Vec<String>)>>>,
    shortest_cache: Mutex<IndexMap<String, Option<(f64, Vec<String>)>>>,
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
        let mut transitions_allow: HashMap<String, HashSet<String>> = HashMap::new();
        for (member, pairs) in &data.transitions {
            transitions_allow.insert(
                member.clone(),
                pairs.iter().map(|(a, b)| format!("{a}\0{b}")).collect(),
            );
        }
        let same_road_pairs: HashSet<String> = data
            .same_road_pairs
            .iter()
            .map(|(a, b)| format!("{a}\0{b}"))
            .collect();

        let mut adj: IndexMap<String, Vec<AdjEntry>> = IndexMap::new();
        let push = |adj: &mut IndexMap<String, Vec<AdjEntry>>, from: &str, e: AdjEntry| {
            adj.entry(from.to_string()).or_default().push(e);
        };
        for e in &data.edges {
            if e.ns.map(|v| v != 0.0).unwrap_or(false) {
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

        // 施設クラスタ（'' 0km リンクの連結成分）
        let cluster_of = {
            let mut parent: HashMap<String, String> = HashMap::new();
            fn find(parent: &mut HashMap<String, String>, x: &str) -> String {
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
            let mut out = HashMap::new();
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
        let idx_of: HashMap<String, usize> = node_ids
            .iter()
            .enumerate()
            .map(|(i, id)| (id.clone(), i))
            .collect();
        let n = node_ids.len();
        let mut adj_to: Vec<Vec<usize>> = Vec::with_capacity(n);
        let mut adj_km: Vec<Vec<f64>> = Vec::with_capacity(n);
        let mut adj_entry: Vec<Vec<AdjEntry>> = Vec::with_capacity(n);
        let mut entry_offsets: Vec<usize> = Vec::with_capacity(n);
        let mut entry_count = 0usize;
        let mut edge_first: HashMap<usize, (usize, AdjEntry)> = HashMap::new();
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
            let mut tos = Vec::new();
            let mut kms = Vec::new();
            for e in &entries {
                let v = idx_of[&e.to];
                tos.push(v);
                kms.push(e.km);
                let global_idx = entry_count;
                entry_count += 1;
                edge_first
                    .entry(u * n + v)
                    .or_insert_with(|| (global_idx, e.clone()));
            }
            adj_to.push(tos);
            adj_km.push(kms);
            adj_entry.push(entries);
        }

        Graph {
            adj,
            node_meta: data.nodes.clone(),
            restricted_edges,
            restricted_pairs,
            transitions_allow,
            same_road_pairs,
            cluster_of,
            node_ids,
            idx_of,
            adj_to,
            adj_km,
            adj_entry,
            entry_offsets,
            entry_count,
            edge_first,
            candidate_cache: Mutex::new(IndexMap::new()),
            shortest_cache: Mutex::new(IndexMap::new()),
        }
    }

    pub fn restricted_pairs_len(&self) -> usize {
        self.restricted_pairs.len()
    }

    pub fn path_uses_restricted_pair(&self, path: &[String]) -> bool {
        if self.restricted_pairs.is_empty() {
            return false;
        }
        let mut used = HashSet::new();
        for w in path.windows(2) {
            let k = edge_key(&w[0], &w[1]);
            if self.restricted_edges.contains(&k) {
                used.insert(k);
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
            let pair = if ra < rb {
                format!("{ra}\0{rb}")
            } else {
                format!("{rb}\0{ra}")
            };
            if self.same_road_pairs.contains(&pair) {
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

    fn dijkstra_path_idx(
        &self,
        src: usize,
        dst: usize,
        banned_nodes: &[usize],
        banned_edges: &[usize],
        weights: Option<&[f64]>,
    ) -> (f64, Option<Vec<usize>>) {
        // スクラッチはスレッドローカル再利用（TS の stamp 再利用と同等。
        // アルゴリズム・同点処理は不変で答えは同一）。
        struct Scratch {
            dist: Vec<f64>,
            prev: Vec<i64>,
            stamp: Vec<i32>,
            edge_stamp: Vec<i32>,
            hd: Vec<f64>,
            hn: Vec<usize>,
            gen: i32,
            edge_gen: i32,
        }
        thread_local! {
            static SCRATCH: std::cell::RefCell<Scratch> = const {
                std::cell::RefCell::new(Scratch {
                    dist: Vec::new(),
                    prev: Vec::new(),
                    stamp: Vec::new(),
                    edge_stamp: Vec::new(),
                    hd: Vec::new(),
                    hn: Vec::new(),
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
                sc.gen = 0;
            }
            if sc.edge_stamp.len() < n * n {
                sc.edge_stamp.resize(n * n, 0);
                sc.edge_gen = 0;
            }
            sc.gen += 1;
            if sc.gen == i32::MAX {
                sc.stamp.iter_mut().for_each(|x| *x = 0);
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
            for &be in banned_edges {
                sc.edge_stamp[be] = edge_gen;
            }
            for d in sc.dist.iter_mut() {
                *d = f64::INFINITY;
            }
            for p in sc.prev.iter_mut() {
                *p = -1;
            }
            sc.dist[src] = 0.0;
            sc.hd.clear();
            sc.hn.clear();
            sc.hd.push(0.0);
            sc.hn.push(src);
            let Scratch {
                dist,
                prev,
                stamp,
                edge_stamp,
                hd,
                hn,
                ..
            } = &mut *sc;
            while !hd.is_empty() {
                let d0 = hd[0];
                let u = hn[0];
                let ld = hd.pop().unwrap();
                let ln = hn.pop().unwrap();
                if !hd.is_empty() {
                    hd[0] = ld;
                    hn[0] = ln;
                    let mut i = 0usize;
                    loop {
                        let l = 2 * i + 1;
                        let r = l + 1;
                        let mut m = i;
                        if l < hd.len() && (hd[l] < hd[m] || (hd[l] == hd[m] && hn[l] < hn[m])) {
                            m = l;
                        }
                        if r < hd.len() && (hd[r] < hd[m] || (hd[r] == hd[m] && hn[r] < hn[m])) {
                            m = r;
                        }
                        if m == i {
                            break;
                        }
                        hd.swap(m, i);
                        hn.swap(m, i);
                        i = m;
                    }
                }
                if d0 > dist[u] {
                    continue;
                }
                if u == dst {
                    break;
                }
                let tos = &self.adj_to[u];
                let kms = &self.adj_km[u];
                for i in 0..tos.len() {
                    let v = tos[i];
                    if stamp[v] == gen {
                        continue;
                    }
                    if edge_stamp[u * n + v] == edge_gen {
                        continue;
                    }
                    let w = match weights {
                        Some(w) => w[self.entry_offsets[u] + i],
                        None => kms[i],
                    };
                    let nd = d0 + w;
                    if nd < dist[v] - 1e-9 {
                        dist[v] = nd;
                        prev[v] = u as i64;
                        hd.push(nd);
                        hn.push(v);
                        let mut j = hd.len() - 1;
                        while j > 0 {
                            let parent = (j - 1) >> 1;
                            if !(hd[j] < hd[parent]
                                || (hd[j] == hd[parent] && hn[j] < hn[parent]))
                            {
                                break;
                            }
                            hd.swap(j, parent);
                            hn.swap(j, parent);
                            j = parent;
                        }
                    }
                }
            }
            if dist[dst] == f64::INFINITY {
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
        let (dist, path) = self.dijkstra_path_idx(si, di, &bn, &be, weights);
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
    ) -> Vec<(f64, Vec<String>)> {
        let (ai, bi) = match (self.idx_of.get(a), self.idx_of.get(b)) {
            (Some(&ai), Some(&bi)) => (ai, bi),
            _ => return Vec::new(),
        };
        let n = self.node_ids.len();
        let (first_dist, first_path) =
            self.dijkstra_path_idx(ai, bi, &[], &[], weights);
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
        let mut candidates: Vec<(f64, Vec<usize>)> = Vec::new();
        let mut seen: HashSet<Vec<usize>> = HashSet::new();
        seen.insert(first_path);
        for _ in 0..k.saturating_sub(1) {
            let prev_path = results.last().unwrap().1.clone();
            for i in 0..prev_path.len().saturating_sub(1) {
                let root = &prev_path[..i + 1];
                let mut banned_edges: Vec<usize> = Vec::new();
                for (_, rp) in &results {
                    if rp.len() > i && &rp[..i + 1] == root {
                        banned_edges.push(rp[i] * n + rp[i + 1]);
                        banned_edges.push(rp[i + 1] * n + rp[i]);
                    }
                }
                let banned_nodes: &[usize] = &root[..root.len() - 1];
                let (_, spur) = self.dijkstra_path_idx(
                    *root.last().unwrap(),
                    bi,
                    banned_nodes,
                    &banned_edges,
                    weights,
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
                candidates.push((cost, total));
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
            results.push(best);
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
    ) -> Vec<(f64, Vec<String>)> {
        let cache_key: Option<String> = if weights.is_none() {
            Some(format!("{a}\0{b}\0{k}\0{}\0km", js_num(max_ratio)))
        } else if let Some(wk) = weight_key {
            Some(format!("{a}\0{b}\0{k}\0{}\0{wk}", js_num(max_ratio)))
        } else {
            None
        };
        if let Some(key) = &cache_key {
            if let Some(hit) = self.candidate_cache.lock().unwrap().get(key) {
                return hit.clone();
            }
        }
        let result = self.candidate_paths_inner(a, b, k, max_ratio, weights);
        if let Some(key) = cache_key {
            let mut cache = self.candidate_cache.lock().unwrap();
            if cache.len() >= 60000 {
                cache.clear();
            }
            cache.insert(key, result.clone());
        }
        result
    }

    fn candidate_paths_inner(
        &self,
        a: &str,
        b: &str,
        k: usize,
        max_ratio: f64,
        weights: Option<&[f64]>,
    ) -> Vec<(f64, Vec<String>)> {
        let mut paths = self.k_shortest(a, b, k, weights);
        if paths.is_empty() {
            return Vec::new();
        }
        let dmin_unrestricted = paths[0].0;
        if !self.restricted_pairs.is_empty()
            && paths.iter().any(|(_, p)| self.path_uses_restricted_pair(p))
        {
            paths = self
                .k_shortest(a, b, 40, weights)
                .into_iter()
                .filter(|(_, p)| !self.path_uses_restricted_pair(p))
                .collect();
            if paths.is_empty() {
                if weights.is_some() {
                    return Vec::new();
                }
                let sp = match self.shortest_path(a, b) {
                    Some(sp) => sp,
                    None => return Vec::new(),
                };
                if sp.0 > max_ratio * dmin_unrestricted + 1e-9 {
                    return Vec::new();
                }
                return vec![sp];
            }
            let dmin = paths[0].0;
            return paths
                .into_iter()
                .filter(|(d, _)| *d <= max_ratio * dmin + 1e-9)
                .take(k)
                .collect();
        }
        let dmin = paths[0].0;
        paths
            .into_iter()
            .filter(|(d, _)| *d <= max_ratio * dmin + 1e-9)
            .collect()
    }

    pub fn path_steps(&self, path: &[String]) -> Vec<Step> {
        let mut steps = Vec::new();
        for w in path.windows(2) {
            let (u, v) = (&w[0], &w[1]);
            let e = match self.edge(u, v) {
                Some(e) => e,
                None => continue,
            };
            for (km, cls, _) in &e.parts {
                steps.push(Step {
                    km: *km,
                    cls: *cls,
                    route: e.route.clone(),
                    from_fac: Rc::from(self.facility_name(u).as_str()),
                    to_fac: Rc::from(self.facility_name(v).as_str()),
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
        let cache_key = format!("{a}\0{b}");
        if let Some(hit) = self.shortest_cache.lock().unwrap().get(&cache_key) {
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
            if cache.len() >= 100000 {
                cache.clear();
            }
            cache.insert(cache_key, result.clone());
        }
        result
    }

    fn dijkstra_path_restricted(&self, a: &str, b: &str) -> Option<(f64, Vec<String>)> {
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
