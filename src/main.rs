// rsfare: RouteSearch 料金エンジン Rust 移植 CLI
//   rsfare precompute --data-dir <api/data> --out-dir <out> [--parallel N]
//                     [--origins id,id] [--shard-range A-B] [--limit-origins N]
//                     [--worker-id i --workers N]
//   rsfare verify-vectors --data-dir <dir> --vectors <jsonl>
//   rsfare bench-origin --data-dir <dir> --origin <id>
//   rsfare fare --data-dir <dir> <from> <to> <class>
//   rsfare fare-batch --data-dir <dir> --input <jsonl> [--out <jsonl>] [--parallel N]
// 全コマンド共通: --flags name=on,other=off（環境変数
// RSFARE_FLAG_<NAME> でも指定可。フラグ一覧は src/flags.rs）
mod data;
mod engine;
mod fare;
mod flags;
mod fixed;
mod graph;
mod route_names;
mod shard;
mod types;

use data::{load_store, Store};
use fare::{get_fare, to_class_result, FareResult};
use shard::{build_meta, encode_meta, encode_shard, validate_encodable, ClassResult};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;
use types::VEHICLE_CLASSES;

// エンジン版。計算結果に影響し得る変更を入れたら必ず上げること。
// manifest に記録され、再開判定で照合される（旧版の結果を再利用しない）。
const ENGINE_VERSION: &str = "rsfare-16"; // rsfare-15 + 変更群フラグ化・ETC優先を既定OFF（通常優先）・救済は通常探索無回答時のみ（既存回答を置換しない）。フラグはmanifestにも記録

fn parse_args(args: &[String]) -> (Vec<String>, HashMap<String, String>, HashSet<String>) {
    let mut positional = Vec::new();
    let mut opts: HashMap<String, String> = HashMap::new();
    let mut flags: HashSet<String> = HashSet::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if let Some(rest) = arg.strip_prefix("--") {
            if let Some(eq) = rest.find('=') {
                opts.insert(rest[..eq].to_string(), rest[eq + 1..].to_string());
            } else if i + 1 < args.len() && !args[i + 1].starts_with("--") {
                opts.insert(rest.to_string(), args[i + 1].clone());
                i += 1;
            } else {
                flags.insert(rest.to_string());
            }
        } else {
            positional.push(arg.clone());
        }
        i += 1;
    }
    (positional, opts, flags)
}

fn collect_extra_strings(store: &Store) -> Vec<String> {
    // common.mjs collectExtraStrings 相当（集合 → JS sort）
    let mut set: HashSet<String> = HashSet::new();
    set.insert(String::new());
    for n in &store.meta.nodes {
        set.insert(n.route.clone());
        set.insert(n.route_name.clone());
        set.insert(n.company.clone());
    }
    if let Some(fixed) = &store.meta.fixed {
        for (id, net) in &fixed.networks {
            set.insert(id.clone());
            set.insert(net.name.clone());
        }
        if let Some(pair_networks) = &fixed.pair_networks {
            for (id, net) in pair_networks {
                set.insert(id.clone());
                set.insert(net.name.clone());
            }
        }
    }
    if let Some(graph) = &store.meta.graph_data {
        for e in &graph.edges {
            set.insert(e.route.clone());
        }
        for g in graph.nodes.values() {
            set.insert(g.route.clone());
            set.insert(g.company.clone());
        }
    }
    // breakdown の route_name は名称表（route_names）で解決され、表に無い
    // 路線は「有料道路」、両端路線不明時は route_id "TOLL_ROAD" になるため、
    // 名称表のキー/値とこの2文字列も文字列テーブルに含める。
    for (id, name) in crate::route_names::ROUTE_NAMES {
        set.insert(id.to_string());
        set.insert(name.to_string());
    }
    set.insert("有料道路".to_string());
    set.insert("TOLL_ROAD".to_string());
    let mut out: Vec<String> = set.into_iter().collect();
    out.sort();
    out
}

fn shard_file_name(origin_index: usize) -> String {
    format!("shard-{origin_index:05}.bin")
}

fn read_manifests(out_dir: &Path) -> HashMap<usize, serde_json::Value> {
    let mut by_origin: HashMap<usize, serde_json::Value> = HashMap::new();
    let entries = match std::fs::read_dir(out_dir) {
        Ok(e) => e,
        Err(_) => return by_origin,
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.starts_with("manifest-") && n.ends_with(".jsonl"))
        .collect();
    names.sort();
    for name in names {
        if let Ok(text) = std::fs::read_to_string(out_dir.join(&name)) {
            for line in text.lines() {
                if line.trim().is_empty() {
                    continue;
                }
                if let Ok(row) = serde_json::from_str::<serde_json::Value>(line) {
                    if let Some(idx) = row.get("originIndex").and_then(|v| v.as_u64()) {
                        by_origin.insert(idx as usize, row);
                    }
                }
            }
        }
    }
    by_origin
}

fn is_complete(out_dir: &Path, row: Option<&serde_json::Value>, data_version: &str) -> bool {
    let row = match row {
        Some(r) => r,
        None => return false,
    };
    if row.get("dataVersion").and_then(|v| v.as_str()) != Some(data_version) {
        return false;
    }
    if row.get("format").and_then(|v| v.as_str()) != Some("bin") {
        return false;
    }
    // エンジン版が違う（版記録の無い旧 manifest 含む）結果は再利用しない
    if row.get("engineVersion").and_then(|v| v.as_str()) != Some(ENGINE_VERSION) {
        return false;
    }
    // フラグが違う結果も再利用しない（ablation の混線防止）
    if row.get("flags").and_then(|v| v.as_str()) != Some(flags::flags().summary().as_str()) {
        return false;
    }
    let file = row
        .get("file")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            shard_file_name(row.get("originIndex").and_then(|v| v.as_u64()).unwrap_or(0) as usize)
        });
    let bytes = row.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0);
    match std::fs::metadata(out_dir.join(file)) {
        Ok(m) => m.len() == bytes && bytes > 0,
        Err(_) => false,
    }
}

fn compute_origin(
    store: &Store,
    origin_index: usize,
    string_set: &HashSet<String>,
    node_id_set: &HashSet<String>,
) -> Result<(Vec<Vec<ClassResult>>, usize, usize, HashMap<String, usize>), String> {
    compute_origin_limited(store, origin_index, string_set, node_id_set, usize::MAX)
}

fn compute_origin_limited(
    store: &Store,
    origin_index: usize,
    string_set: &HashSet<String>,
    node_id_set: &HashSet<String>,
    limit_dests: usize,
) -> Result<(Vec<Vec<ClassResult>>, usize, usize, HashMap<String, usize>), String> {
    let origin = &store.meta.nodes[origin_index];
    let graph = store.graph.as_ref();
    let mut results: Vec<Vec<ClassResult>> = Vec::with_capacity(store.meta.nodes.len());
    let mut ok_count = 0usize;
    let mut no_count = 0usize;
    let mut source_counts: HashMap<String, usize> = HashMap::new();
    let progress = std::env::var("RSFARE_PROGRESS").map(|v| v.parse::<usize>().unwrap_or(100)).unwrap_or(0);
    let t_origin = Instant::now();
    for (dest_idx, dest) in store.meta.nodes.iter().take(limit_dests).enumerate() {
        if progress > 0 && (dest_idx + 1) % progress == 0 {
            eprintln!(
                "  {} dest {}/{} elapsed={:.1}s",
                origin.id,
                dest_idx + 1,
                store.meta.nodes.len(),
                t_origin.elapsed().as_secs_f64()
            );
        }
        let mut per_class: Vec<ClassResult> = Vec::with_capacity(5);
        for vc in VEHICLE_CLASSES {
            let result = get_fare(store, graph, &origin.id, &dest.id, vc);
            let cr = to_class_result(result);
            if let Some(problem) = validate_encodable(&cr, string_set, node_id_set) {
                return Err(format!(
                    "encode 不能: {} -> {} ({}): {problem}",
                    origin.id,
                    dest.id,
                    vc.name()
                ));
            }
            match &cr {
                ClassResult::Ok { source, .. } => {
                    ok_count += 1;
                    *source_counts.entry(source.to_string()).or_insert(0) += 1;
                }
                ClassResult::Err { .. } => no_count += 1,
            }
            per_class.push(cr);
        }
        results.push(per_class);
    }
    Ok((results, ok_count, no_count, source_counts))
}

fn cmd_precompute(opts: &HashMap<String, String>) -> i32 {
    let data_dir = PathBuf::from(opts.get("data-dir").cloned().unwrap_or_else(|| "data".into()));
    let out_dir = PathBuf::from(
        opts.get("out-dir")
            .cloned()
            .unwrap_or_else(|| "precompute-out".into()),
    );
    let parallel: usize = opts
        .get("parallel")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let worker_id: usize = opts
        .get("worker-id")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let workers: usize = opts.get("workers").and_then(|v| v.parse().ok()).unwrap_or(1);
    if workers < 1 || worker_id >= workers || parallel < 1 {
        eprintln!("--worker-id/--workers/--parallel が不正");
        return 2;
    }
    if let Err(e) = std::fs::create_dir_all(&out_dir) {
        eprintln!("out-dir 作成失敗: {e}");
        return 1;
    }
    let t_load = Instant::now();
    let mut store = match load_store(&data_dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("データ読み込み失敗: {e}");
            return 1;
        }
    };
    store.build_proxy_weights();
    let data_version = store.meta.data_version.clone();
    let node_count = store.meta.nodes.len();
    println!(
        "data_version={data_version} nodes={node_count} dataDir={} outDir={} parallel={parallel} worker={worker_id}/{workers} load={:.1}s",
        data_dir.display(),
        out_dir.display(),
        t_load.elapsed().as_secs_f64()
    );

    let index_by_id: HashMap<String, usize> = store
        .meta
        .nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.id.clone(), i))
        .collect();
    let mut selected: Vec<usize> = (0..node_count).collect();
    if let Some(origins) = opts.get("origins") {
        selected = Vec::new();
        for id in origins.split(',') {
            match index_by_id.get(id.trim()) {
                Some(&i) => selected.push(i),
                None => {
                    eprintln!("未知の起点ID: {id}");
                    return 2;
                }
            }
        }
    }
    if let Some(range) = opts.get("shard-range") {
        let parts: Vec<&str> = range.split('-').collect();
        if parts.len() != 2 {
            eprintln!("--shard-range は A-B 形式: {range}");
            return 2;
        }
        let (a, b): (usize, usize) = match (parts[0].parse(), parts[1].parse()) {
            (Ok(a), Ok(b)) => (a, b),
            _ => {
                eprintln!("--shard-range は A-B 形式: {range}");
                return 2;
            }
        };
        if a > b || b >= node_count {
            eprintln!("--shard-range が範囲外: {a}-{b} (nodes={node_count})");
            return 2;
        }
        selected.retain(|i| *i >= a && *i <= b);
    }
    selected.retain(|i| i % workers == worker_id);
    if let Some(limit) = opts.get("limit-origins").and_then(|v| v.parse::<usize>().ok()) {
        selected.truncate(limit);
    }

    let manifest = read_manifests(&out_dir);
    for row in manifest.values() {
        let dv = row.get("dataVersion").and_then(|v| v.as_str()).unwrap_or("");
        if dv != data_version {
            eprintln!(
                "出力先に別 data_version のマニフェストがある: {dv} != {data_version}。出力先を data_version ごとに分けること: {}",
                out_dir.display()
            );
            return 2;
        }
    }
    let done: HashSet<usize> = selected
        .iter()
        .copied()
        .filter(|i| is_complete(&out_dir, manifest.get(i), &data_version))
        .collect();
    let todo: Vec<usize> = selected
        .iter()
        .copied()
        .filter(|i| !done.contains(i))
        .collect();
    println!(
        "担当起点 {} 件（完了済み {} / 未計算 {}）",
        selected.len(),
        done.len(),
        todo.len()
    );
    if todo.is_empty() {
        println!("全て完了済み（スキップ）");
        return 0;
    }

    let extra_strings = collect_extra_strings(&store);
    let meta = match build_meta(&data_version, &store.meta.nodes, &extra_strings) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("buildMeta 失敗: {e}");
            return 1;
        }
    };
    let meta_bytes = match encode_meta(&meta) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("encodeMeta 失敗: {e}");
            return 1;
        }
    };
    {
        let tmp = out_dir.join(format!("meta.bin.tmp-{}", std::process::id()));
        if std::fs::write(&tmp, &meta_bytes).is_err()
            || std::fs::rename(&tmp, out_dir.join("meta.bin")).is_err()
        {
            eprintln!("meta.bin 書き込み失敗");
            return 1;
        }
        println!(
            "meta.bin {} bytes (extraStrings={}, key=precompute/{data_version}/meta.bin)",
            meta_bytes.len(),
            extra_strings.len()
        );
    }
    let string_set: HashSet<String> = meta.strings.iter().cloned().collect();
    let node_id_set: HashSet<String> = store.meta.nodes.iter().map(|n| n.id.clone()).collect();

    let store = Arc::new(store);
    let meta = Arc::new(meta);
    let string_set = Arc::new(string_set);
    let node_id_set = Arc::new(node_id_set);
    let todo = Arc::new(todo);
    let next = Arc::new(AtomicUsize::new(0));
    let completed = Arc::new(AtomicUsize::new(0));
    let total_selected = selected.len();
    let done_count = done.len();
    let run_start = Instant::now();
    let mut handles = Vec::new();
    for tid in 0..parallel {
        let store = Arc::clone(&store);
        let meta = Arc::clone(&meta);
        let string_set = Arc::clone(&string_set);
        let node_id_set = Arc::clone(&node_id_set);
        let todo = Arc::clone(&todo);
        let next = Arc::clone(&next);
        let completed = Arc::clone(&completed);
        let out_dir = out_dir.clone();
        let data_version = data_version.clone();
        handles.push(std::thread::spawn(move || -> Result<(), String> {
            let manifest_path = out_dir.join(format!("manifest-{}.jsonl", worker_id * 1000 + tid));
            let mut manifest_file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&manifest_path)
                .map_err(|e| format!("manifest open: {e}"))?;
            loop {
                let idx = next.fetch_add(1, Ordering::SeqCst);
                if idx >= todo.len() {
                    break;
                }
                let origin_index = todo[idx];
                let origin_id = store.meta.nodes[origin_index].id.clone();
                let t0 = Instant::now();
                let (results, ok_count, no_count, source_counts) =
                    compute_origin(&store, origin_index, &string_set, &node_id_set)?;
                if results.len() != store.meta.nodes.len() {
                    return Err(format!(
                        "宛先数がノード数と一致しない: {} != {}（シャードは書かない）",
                        results.len(),
                        store.meta.nodes.len()
                    ));
                }
                let data = encode_shard(&meta, origin_index, &results)?;
                let name = shard_file_name(origin_index);
                let tmp = out_dir.join(format!("{name}.tmp-{}-{tid}", std::process::id()));
                std::fs::write(&tmp, &data).map_err(|e| format!("shard write: {e}"))?;
                std::fs::rename(&tmp, out_dir.join(&name))
                    .map_err(|e| format!("shard rename: {e}"))?;
                let elapsed_ms = t0.elapsed().as_millis() as u64;
                let row = serde_json::json!({
                    "originIndex": origin_index,
                    "originId": origin_id,
                    "file": name,
                    "format": "bin",
                    "bytes": data.len(),
                    "okCount": ok_count,
                    "noAnswerCount": no_count,
                    "sourceCounts": source_counts,
                    "elapsedMs": elapsed_ms,
                    "dataVersion": data_version,
                    "engineVersion": ENGINE_VERSION,
                    "flags": flags::flags().summary(),
                    "finishedAt": chrono_now_iso(),
                });
                writeln!(manifest_file, "{row}").map_err(|e| format!("manifest write: {e}"))?;
                manifest_file.flush().ok();
                let done_now = completed.fetch_add(1, Ordering::SeqCst) + 1;
                let cum = run_start.elapsed().as_secs_f64();
                let remaining = todo.len() - done_now;
                let eta = if remaining > 0 {
                    cum / done_now as f64 * remaining as f64
                } else {
                    0.0
                };
                println!(
                    "[{}/{}] {} idx={} ok={} no={} {} bytes elapsed={:.1}s cum={:.1}s eta={:.1}s",
                    done_count + done_now,
                    total_selected,
                    origin_id,
                    origin_index,
                    ok_count,
                    no_count,
                    data.len(),
                    t0.elapsed().as_secs_f64(),
                    cum,
                    eta
                );
                std::io::stdout().flush().ok();
            }
            Ok(())
        }));
    }
    let mut exit = 0;
    for h in handles {
        match h.join() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                eprintln!("ワーカーエラー: {e}（未完了起点は再実行で再開）");
                exit = 1;
            }
            Err(_) => {
                eprintln!("ワーカースレッドが panic した（未完了起点は再実行で再開）");
                exit = 1;
            }
        }
    }
    println!(
        "--- summary --- wall={:.1}s",
        run_start.elapsed().as_secs_f64()
    );
    exit
}

fn chrono_now_iso() -> String {
    // 外部クレートなしで UTC ISO8601 を作る（マニフェストの記録用）
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // civil from days (Howard Hinnant algorithm)
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}.000Z")
}

fn load_store_or_exit(data_dir: &Path) -> Option<Store> {
    let t = Instant::now();
    match load_store(data_dir) {
        Ok(mut s) => {
            s.build_proxy_weights();
            eprintln!(
                "loaded data_version={} nodes={} in {:.1}s",
                s.meta.data_version,
                s.meta.nodes.len(),
                t.elapsed().as_secs_f64()
            );
            Some(s)
        }
        Err(e) => {
            eprintln!("データ読み込み失敗: {e}");
            None
        }
    }
}

fn cmd_verify_vectors(opts: &HashMap<String, String>) -> i32 {
    let data_dir = PathBuf::from(opts.get("data-dir").cloned().unwrap_or_else(|| "data".into()));
    let vectors = match opts.get("vectors") {
        Some(v) => PathBuf::from(v),
        None => {
            eprintln!("--vectors が必要");
            return 2;
        }
    };
    let parallel: usize = opts
        .get("parallel")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let store = match load_store_or_exit(&data_dir) {
        Some(s) => Arc::new(s),
        None => return 1,
    };
    let text = match std::fs::read_to_string(&vectors) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("vectors 読み込み失敗: {e}");
            return 1;
        }
    };
    let lines: Vec<String> = text.lines().filter(|l| !l.trim().is_empty()).map(|l| l.to_string()).collect();
    let total = lines.len();
    let lines = Arc::new(lines);
    let next = Arc::new(AtomicUsize::new(0));
    let mismatch = Arc::new(AtomicUsize::new(0));
    let compared = Arc::new(AtomicUsize::new(0));
    let t0 = Instant::now();
    let mut handles = Vec::new();
    for _ in 0..parallel.max(1) {
        let store = Arc::clone(&store);
        let lines = Arc::clone(&lines);
        let next = Arc::clone(&next);
        let mismatch = Arc::clone(&mismatch);
        let compared = Arc::clone(&compared);
        handles.push(std::thread::spawn(move || {
            let graph = store.graph.as_ref();
            loop {
                let idx = next.fetch_add(1, Ordering::SeqCst);
                if idx >= lines.len() {
                    break;
                }
                let mut diffs: Vec<String> = Vec::new();
                let v: serde_json::Value = match serde_json::from_str(&lines[idx]) {
                    Ok(v) => v,
                    Err(e) => {
                        diffs.push(format!("ベクタ行が JSON として壊れている: {e}"));
                        serde_json::Value::Null
                    }
                };
                let from = v["from"].as_str().unwrap_or("");
                let to = v["to"].as_str().unwrap_or("");
                if from.is_empty() || to.is_empty() {
                    diffs.push("from/to が無い".to_string());
                }
                let vc = match types::VehicleClass::from_name(v["class"].as_str().unwrap_or("")) {
                    Some(vc) => vc,
                    None => {
                        diffs.push(format!("未知の車種: {}", v["class"]));
                        types::VehicleClass::Ordinary
                    }
                };
                let exp_ok = match v["ok"].as_bool() {
                    Some(b) => b,
                    None => {
                        diffs.push("ok が bool でない".to_string());
                        false
                    }
                };
                if diffs.is_empty() {
                    let result = get_fare(&store, graph, from, to, vc);
                    match (&result, exp_ok) {
                        (FareResult::Ok(body), true) => {
                            match v["source"].as_str() {
                                Some(exp) if body.source == exp => {}
                                other => diffs.push(format!("source {} != {other:?}", body.source)),
                            }
                            for (slot, val) in [
                                ("normal", body.fares.normal),
                                ("etc", body.fares.etc),
                                ("midnight", body.fares.midnight),
                                ("holiday", body.fares.holiday),
                            ] {
                                // 欠落（None）と null は区別する。欠落は不一致
                                match v["fares"].get(slot) {
                                    None => diffs.push(format!("fares.{slot} が欠落")),
                                    Some(exp_v) => {
                                        let exp = exp_v.as_f64();
                                        if !exp_v.is_null() && exp.is_none() {
                                            diffs.push(format!("fares.{slot} が数値でも null でもない: {exp_v}"));
                                        } else if val != exp {
                                            diffs.push(format!("fares.{slot} {val:?} != {exp:?}"));
                                        }
                                    }
                                }
                            }
                            match v.get("distance_km") {
                                None => diffs.push("distance_km が欠落".to_string()),
                                Some(exp_v) => {
                                    let exp = exp_v.as_f64();
                                    if !exp_v.is_null() && exp.is_none() {
                                        diffs.push(format!("distance_km が数値でも null でもない: {exp_v}"));
                                    } else if body.distance_km != exp {
                                        diffs.push(format!(
                                            "distance_km {:?} != {:?}",
                                            body.distance_km, exp
                                        ));
                                    }
                                }
                            }
                            match v["passed"].as_array() {
                                None => diffs.push("passed が配列でない".to_string()),
                                Some(arr) => {
                                    if arr.iter().any(|x| !x.is_string()) {
                                        diffs.push("passed に文字列でない要素がある".to_string());
                                    } else {
                                        let exp_passed: Vec<String> = arr
                                            .iter()
                                            .map(|x| x.as_str().unwrap_or("").to_string())
                                            .collect();
                                        let got_passed: Vec<String> =
                                            body.passed.iter().map(|(id, _)| id.clone()).collect();
                                        if got_passed != exp_passed {
                                            diffs.push(format!("passed {got_passed:?} != {exp_passed:?}"));
                                        }
                                    }
                                }
                            }
                            // breakdown は任意（rerun1 ベクタには無い）。ある場合は厳格に見る
                            if let Some(bd) = v.get("breakdown") {
                                match bd.as_array() {
                                    None => diffs.push("breakdown が配列でない".to_string()),
                                    Some(exp_bd) => {
                                        if body.breakdown.len() != exp_bd.len() {
                                            diffs.push(format!(
                                                "breakdown len {} != {}",
                                                body.breakdown.len(),
                                                exp_bd.len()
                                            ));
                                        } else {
                                            for (got, exp) in body.breakdown.iter().zip(exp_bd.iter()) {
                                                if got.route_id != exp["route_id"].as_str().unwrap_or("")
                                                    || got.route_name != exp["route_name"].as_str().unwrap_or("")
                                                    || got.company_id != exp["company_id"].as_str().unwrap_or("")
                                                    || exp["route_id"].as_str().is_none()
                                                    || exp["route_name"].as_str().is_none()
                                                    || exp["company_id"].as_str().is_none()
                                                    || Some(got.km) != exp["km"].as_f64()
                                                    || Some(got.fare_share) != exp["fare_share"].as_f64()
                                                {
                                                    diffs.push(format!(
                                                        "breakdown {got:?} != {exp}"
                                                    ));
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        (FareResult::Err(reason), false) => {
                            match v["reason"].as_str() {
                                Some(exp) if !exp.is_empty() && reason == exp => {}
                                other => diffs.push(format!("reason {reason} != {other:?}")),
                            }
                        }
                        (FareResult::Ok(_), false) => {
                            diffs.push("ok=true != expected ok=false".to_string());
                        }
                        (FareResult::Err(reason), true) => {
                            diffs.push(format!("ok=false ({reason}) != expected ok=true"));
                        }
                    }
                }
                compared.fetch_add(1, Ordering::SeqCst);
                if !diffs.is_empty() {
                    let n = mismatch.fetch_add(1, Ordering::SeqCst) + 1;
                    if n <= 50 {
                        println!(
                            "MISMATCH line {} {from} -> {to} ({}): {}",
                            idx + 1,
                            vc.name(),
                            diffs.join("; ")
                        );
                    }
                }
            }
        }));
    }
    let mut join_failed = false;
    for h in handles {
        if h.join().is_err() {
            join_failed = true;
            eprintln!("verify-vectors ワーカーが panic した");
        }
    }
    let mm = mismatch.load(Ordering::SeqCst);
    let cmp = compared.load(Ordering::SeqCst);
    println!(
        "verify-vectors: total={total} compared={cmp} match={} mismatch={mm} elapsed={:.1}s",
        cmp.saturating_sub(mm),
        t0.elapsed().as_secs_f64()
    );
    if mm == 0 && cmp == total && !join_failed {
        0
    } else {
        if cmp != total {
            eprintln!("比較件数が総数と一致しない: compared={cmp} total={total}");
        }
        1
    }
}

fn cmd_bench_origin(opts: &HashMap<String, String>) -> i32 {
    let data_dir = PathBuf::from(opts.get("data-dir").cloned().unwrap_or_else(|| "data".into()));
    let origin_id = match opts.get("origin") {
        Some(o) => o.clone(),
        None => {
            eprintln!("--origin が必要");
            return 2;
        }
    };
    let store = match load_store_or_exit(&data_dir) {
        Some(s) => s,
        None => return 1,
    };
    let origin_index = match store.meta.node_by_id.get(&origin_id) {
        Some(&i) => i,
        None => {
            eprintln!("未知の起点ID: {origin_id}");
            return 2;
        }
    };
    let extra = collect_extra_strings(&store);
    let meta = build_meta(&store.meta.data_version, &store.meta.nodes, &extra).unwrap();
    let string_set: HashSet<String> = meta.strings.iter().cloned().collect();
    let node_id_set: HashSet<String> = store.meta.nodes.iter().map(|n| n.id.clone()).collect();
    let limit_dests = opts
        .get("limit-dests")
        .and_then(|v| v.parse().ok())
        .unwrap_or(usize::MAX);
    let t0 = Instant::now();
    match compute_origin_limited(&store, origin_index, &string_set, &node_id_set, limit_dests) {
        Ok((results, ok, no, sources)) => {
            let elapsed = t0.elapsed().as_secs_f64();
            let shard = encode_shard(&meta, origin_index, &results).unwrap();
            println!(
                "bench-origin {origin_id} idx={origin_index} dest={} ok={ok} no={no} sources={sources:?} shard={} bytes elapsed={elapsed:.2}s",
                results.len(),
                shard.len()
            );
            eprintln!("stages: {}", fare::stats::report());
            println!(
                "extrapolation: 2649 origins x {elapsed:.2}s = {:.1} core-days; /10 parallel = {:.1} days (this machine, single-thread origin)",
                2649.0 * elapsed / 86400.0,
                2649.0 * elapsed / 86400.0 / 10.0
            );
            0
        }
        Err(e) => {
            eprintln!("計算エラー: {e}");
            1
        }
    }
}

fn fare_result_json(result: &FareResult) -> serde_json::Value {
    match result {
        FareResult::Ok(body) => serde_json::json!({
            "ok": true,
            "source": body.source,
            "fares": {
                "normal": body.fares.normal,
                "etc": body.fares.etc,
                "midnight": body.fares.midnight,
                "holiday": body.fares.holiday,
            },
            "distance_km": body.distance_km,
            "passed": body.passed.iter().map(|(id, _)| id).collect::<Vec<_>>(),
            "breakdown": body.breakdown.iter().map(|r| serde_json::json!({
                "route_id": r.route_id, "route_name": r.route_name,
                "company_id": r.company_id, "km": r.km, "fare_share": r.fare_share,
            })).collect::<Vec<_>>(),
        }),
        FareResult::Err(reason) => serde_json::json!({"ok": false, "reason": reason}),
    }
}

/// 標本実行用バッチ照会。入力 JSONL 1行 = 1照会:
///   {"from": "<node_id>", "to": "<node_id>", "class": "ordinary"}
/// class は省略時 ordinary。from/to の別名として
/// origin/destination、from_id/to_id も受ける。
/// 出力 JSONL は入力順を保ち、各行に from/to/class と
/// fare コマンドと同じ ok/source/fares/distance_km/passed/
/// breakdown（無回答は ok:false と reason）を含む。
fn cmd_fare_batch(opts: &HashMap<String, String>) -> i32 {
    let data_dir = PathBuf::from(opts.get("data-dir").cloned().unwrap_or_else(|| "data".into()));
    let input = match opts.get("input") {
        Some(v) => v.clone(),
        None => {
            eprintln!("--input が必要（JSONL、- で標準入力）");
            return 2;
        }
    };
    let parallel: usize = opts
        .get("parallel")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
        .max(1);
    let text = if input == "-" {
        use std::io::Read;
        let mut buf = String::new();
        match std::io::stdin().read_to_string(&mut buf) {
            Ok(_) => buf,
            Err(e) => {
                eprintln!("標準入力読み込み失敗: {e}");
                return 1;
            }
        }
    } else {
        match std::fs::read_to_string(&input) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("input 読み込み失敗: {e}");
                return 1;
            }
        }
    };
    // 入力を先に全件検証する（壊れた行で途中まで出力しない）。
    let mut queries: Vec<(String, String, types::VehicleClass)> = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let v: serde_json::Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("input {}行目が JSON でない: {e}", i + 1);
                return 2;
            }
        };
        let pick = |keys: &[&str]| -> Option<String> {
            keys.iter()
                .find_map(|k| v.get(k).and_then(|x| x.as_str()).map(|s| s.to_string()))
        };
        let (from, to) = match (
            pick(&["from", "origin", "from_id"]),
            pick(&["to", "destination", "to_id"]),
        ) {
            (Some(f), Some(t)) => (f, t),
            _ => {
                eprintln!("input {}行目に from/to が無い: {line}", i + 1);
                return 2;
            }
        };
        let class_name = pick(&["class", "vehicle_class"]).unwrap_or_else(|| "ordinary".into());
        let vc = match types::VehicleClass::from_name(&class_name) {
            Some(vc) => vc,
            None => {
                eprintln!("input {}行目の車種が未知: {class_name}", i + 1);
                return 2;
            }
        };
        queries.push((from, to, vc));
    }
    let store = match load_store_or_exit(&data_dir) {
        Some(s) => Arc::new(s),
        None => return 1,
    };
    eprintln!(
        "fare-batch: {}件 parallel={parallel} flags={}",
        queries.len(),
        flags::flags().summary()
    );
    let queries = Arc::new(queries);
    let next = Arc::new(AtomicUsize::new(0));
    let results: Arc<std::sync::Mutex<Vec<Option<String>>>> =
        Arc::new(std::sync::Mutex::new(vec![None; queries.len()]));
    let t0 = Instant::now();
    let mut handles = Vec::new();
    for _ in 0..parallel {
        let store = Arc::clone(&store);
        let queries = Arc::clone(&queries);
        let next = Arc::clone(&next);
        let results = Arc::clone(&results);
        handles.push(std::thread::spawn(move || loop {
            let idx = next.fetch_add(1, Ordering::SeqCst);
            if idx >= queries.len() {
                break;
            }
            let (from, to, vc) = &queries[idx];
            let result = get_fare(&store, store.graph.as_ref(), from, to, *vc);
            let mut row = fare_result_json(&result);
            row["from"] = serde_json::json!(from);
            row["to"] = serde_json::json!(to);
            row["class"] = serde_json::json!(vc.name());
            results.lock().unwrap()[idx] = Some(row.to_string());
        }));
    }
    for h in handles {
        if h.join().is_err() {
            eprintln!("fare-batch ワーカーが panic した");
            return 1;
        }
    }
    let results = results.lock().unwrap();
    let mut out_text = String::new();
    for row in results.iter() {
        out_text.push_str(row.as_deref().unwrap_or("{\"ok\":false,\"reason\":\"missing\"}"));
        out_text.push('\n');
    }
    match opts.get("out") {
        Some(path) => {
            if let Err(e) = std::fs::write(path, &out_text) {
                eprintln!("out 書き込み失敗: {e}");
                return 1;
            }
        }
        None => print!("{out_text}"),
    }
    eprintln!(
        "fare-batch: {}件完了 elapsed={:.1}s",
        queries.len(),
        t0.elapsed().as_secs_f64()
    );
    0
}

fn cmd_fare(positional: &[String], opts: &HashMap<String, String>) -> i32 {
    if positional.len() < 3 {
        eprintln!("usage: rsfare fare --data-dir <dir> <from> <to> <class>");
        return 2;
    }
    let data_dir = PathBuf::from(opts.get("data-dir").cloned().unwrap_or_else(|| "data".into()));
    let store = match load_store_or_exit(&data_dir) {
        Some(s) => s,
        None => return 1,
    };
    let vc = types::VehicleClass::from_name(&positional[2]).unwrap_or(types::VehicleClass::Ordinary);
    let t0 = Instant::now();
    let result = get_fare(&store, store.graph.as_ref(), &positional[0], &positional[1], vc);
    let mut row = fare_result_json(&result);
    row["elapsed_ms"] = serde_json::json!(t0.elapsed().as_millis());
    println!("{row}");
    0
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("usage: rsfare <precompute|verify-vectors|bench-origin|fare|fare-batch> [options] [--flags name=on,other=off]");
        std::process::exit(2);
    }
    let (positional, opts, _flags) = parse_args(&args[1..]);
    // フラグはエンジンが触れる前に確定させる（CLI > 環境変数 > 既定）。
    if let Some(spec) = opts.get("flags") {
        if let Err(e) = flags::set_cli_flags(spec) {
            eprintln!("--flags が不正: {e}");
            std::process::exit(2);
        }
    }
    eprintln!("flags: {}", flags::flags().summary());
    let code = match args[0].as_str() {
        "precompute" => cmd_precompute(&opts),
        "verify-vectors" => cmd_verify_vectors(&opts),
        "bench-origin" => cmd_bench_origin(&opts),
        "fare" => cmd_fare(&positional, &opts),
        "fare-batch" => cmd_fare_batch(&opts),
        other => {
            eprintln!("不明なサブコマンド: {other}");
            2
        }
    };
    std::process::exit(code);
}
