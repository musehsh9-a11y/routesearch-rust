// rsfare: RouteSearch 料金エンジン Rust 移植 CLI
//   rsfare precompute --data-dir <api/data> --out-dir <out> [--parallel N]
//                     [--origins id,id] [--shard-range A-B] [--limit-origins N]
//                     [--worker-id i --workers N]
//                     [--dest-worker-id i --dest-workers N | --dest-range A:B]
//                     （宛先レンジ分割。既定は全宛先＝従来通り。部分シャードは
//                      shard-<起点>.d<開始>-<終了>.bin、manifest に destStart/
//                      destEnd を記録。統合は merge-shards）
//   rsfare merge-shards --in-dirs dir1,dir2,... --out-dir <out>
//                     [--origins id,id] [--allow-incomplete]
//                     （部分シャード群を通常シャードへ統合。宛先総数は
//                      in-dirs の meta.bin から読む）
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
use fare::{get_fare, synth_opts_summary, synth_stats_summary, to_class_result, FareResult};
use shard::{
    build_meta, encode_meta, encode_shard_range, merge_shard_parts,
    parse_meta_header, parse_shard, validate_encodable, ClassResult,
};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;
use types::VEHICLE_CLASSES;

// エンジン版。計算結果に影響し得る変更を入れたら必ず上げること。
// manifest に記録され、再開判定で照合される（旧版の結果を再利用しない）。
const ENGINE_VERSION: &str = "rsfare-23"; // rsfare-22 + 合成救済の計算量対策（ゲート前倒し・第2段は逆向き回答ありのみ・部分区間キャッシュ共有・車種共通化と時間上限は環境変数/CLIで任意有効化、2027-01-02）。rsfare-21 + 合成救済の料金付け修正（2区間合算をやめ連結経路を会社別に1本価格付け、2027-01-02）。rsfare-19 + fix3回帰修正3系統統合（A無回答時中継合成救済・B候補収集枠/重複内部leg ban/救済置換主スロット厳密化・C救済leg比較/detour_compare制限/leg_unionラウンドロビン80/ETC専用選択統一/P3許容、compose heavy予算超過再探索はB/C統一）。フラグはmanifestにも記録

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

/// 部分シャードのファイル名（宛先レンジ [start, end)）。
fn partial_shard_file_name(origin_index: usize, dest_start: usize, dest_end: usize) -> String {
    format!("shard-{origin_index:05}.d{dest_start:05}-{dest_end:05}.bin")
}

/// manifest 行の宛先レンジ（部分シャードのみ destStart/destEnd を持つ。
/// 無ければ全宛先＝従来形式）。
fn row_dest_range(row: &serde_json::Value) -> (Option<usize>, Option<usize>) {
    (
        row.get("destStart").and_then(|v| v.as_u64()).map(|v| v as usize),
        row.get("destEnd").and_then(|v| v.as_u64()).map(|v| v as usize),
    )
}

/// manifest を (起点index, destStart, destEnd) で引く。全宛先の行は
/// (起点, None, None)。同じ起点の部分シャードが複数あっても衝突しない。
type ManifestKey = (usize, Option<usize>, Option<usize>);

fn read_manifests(out_dir: &Path) -> HashMap<ManifestKey, serde_json::Value> {
    let mut by_origin: HashMap<ManifestKey, serde_json::Value> = HashMap::new();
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
                        let (ds, de) = row_dest_range(&row);
                        by_origin.insert((idx as usize, ds, de), row);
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
    // 合成救済オプションが違う結果も再利用しない
    if row.get("synthOpts").and_then(|v| v.as_str()) != Some(synth_opts_summary().as_str()) {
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

/// 宛先レンジ [dest_start, dest_end) だけを計算する。各宛先×車種は
/// 独立な get_fare 呼び出しなので、レンジ分割しても結果は不変
/// （スレッドローカルキャッシュの温まり具合だけが速度に効く）。
fn compute_origin_range(
    store: &Store,
    origin_index: usize,
    string_set: &HashSet<String>,
    node_id_set: &HashSet<String>,
    dest_start: usize,
    dest_end: usize,
) -> Result<(Vec<Vec<ClassResult>>, usize, usize, HashMap<String, usize>), String> {
    let origin = &store.meta.nodes[origin_index];
    let graph = store.graph.as_ref();
    let mut results: Vec<Vec<ClassResult>> = Vec::with_capacity(dest_end - dest_start);
    let mut ok_count = 0usize;
    let mut no_count = 0usize;
    let mut source_counts: HashMap<String, usize> = HashMap::new();
    let progress = std::env::var("RSFARE_PROGRESS").map(|v| v.parse::<usize>().unwrap_or(100)).unwrap_or(0);
    let t_origin = Instant::now();
    for (i, dest) in store.meta.nodes[dest_start..dest_end].iter().enumerate() {
        let dest_idx = dest_start + i;
        if progress > 0 && (i + 1) % progress == 0 {
            eprintln!(
                "  {} dest {}/{} (range {}..{}) elapsed={:.1}s",
                origin.id,
                dest_idx + 1,
                store.meta.nodes.len(),
                dest_start,
                dest_end,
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

/// 宛先レンジ分割の指定を [start, end) に解決する。
/// --dest-range A:B（end は排他）と --dest-worker-id/--dest-workers
/// （全宛先を連続レンジに均等分割）のどちらか。指定なし・
/// dest-workers=1 は全宛先（従来通り、部分シャードにしない）。
fn resolve_dest_range(
    opts: &HashMap<String, String>,
    node_count: usize,
) -> Result<(usize, usize), String> {
    let has_range = opts.contains_key("dest-range");
    let has_workers = opts.contains_key("dest-workers") || opts.contains_key("dest-worker-id");
    if has_range && has_workers {
        return Err("--dest-range と --dest-worker-id/--dest-workers は併用できない".into());
    }
    if let Some(spec) = opts.get("dest-range") {
        let (a, b) = spec
            .split_once(':')
            .ok_or_else(|| format!("--dest-range は A:B 形式（B は排他）: {spec}"))?;
        let start: usize = a
            .trim()
            .parse()
            .map_err(|_| format!("--dest-range が不正: {spec}"))?;
        let end: usize = b
            .trim()
            .parse()
            .map_err(|_| format!("--dest-range が不正: {spec}"))?;
        if start >= end || end > node_count {
            return Err(format!(
                "--dest-range が範囲外: {start}:{end} (nodes={node_count})"
            ));
        }
        return Ok((start, end));
    }
    if has_workers {
        let parse_usize = |key: &str, default: usize| -> Result<usize, String> {
            match opts.get(key) {
                None => Ok(default),
                Some(v) => v
                    .trim()
                    .parse()
                    .map_err(|_| format!("--{key} が不正: {v}")),
            }
        };
        let dest_workers = parse_usize("dest-workers", 1)?;
        let dest_worker_id = parse_usize("dest-worker-id", 0)?;
        if dest_workers < 1 || dest_worker_id >= dest_workers {
            return Err("--dest-worker-id/--dest-workers が不正".into());
        }
        if dest_workers > node_count {
            return Err(format!(
                "--dest-workers {dest_workers} がノード数 {node_count} を超える"
            ));
        }
        // 連続レンジ均等分割（余りは先頭側に1ずつ）
        let base = node_count / dest_workers;
        let rem = node_count % dest_workers;
        let start = dest_worker_id * base + dest_worker_id.min(rem);
        let len = base + usize::from(dest_worker_id < rem);
        return Ok((start, start + len));
    }
    Ok((0, node_count))
}


/// 合成救済の計算量対策オプション（fare.rs の環境変数へ反映）。
/// --synth-gate-file <path> / --synth-timeout-ms <ms> /
/// --synth-class-common on|off / --synth-timeout-log <path>
fn apply_synth_opts(opts: &HashMap<String, String>) {
    if let Some(v) = opts.get("synth-gate-file") {
        std::env::set_var("RSFARE_SYNTH_GATE_FILE", v);
    }
    if let Some(v) = opts.get("synth-timeout-ms") {
        std::env::set_var("RSFARE_SYNTH_TIMEOUT_MS", v);
    }
    if let Some(v) = opts.get("synth-class-common") {
        std::env::set_var("RSFARE_SYNTH_CLASS_COMMON", v);
    }
    if let Some(v) = opts.get("synth-stage2-reverse-only") {
        std::env::set_var("RSFARE_SYNTH_STAGE2_REVERSE_ONLY", v);
    }
    if let Some(v) = opts.get("synth-timeout-log") {
        std::env::set_var("RSFARE_SYNTH_TIMEOUT_LOG", v);
    }
}

fn cmd_precompute(opts: &HashMap<String, String>) -> i32 {
    apply_synth_opts(opts);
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
    let (dest_start, dest_end) = match resolve_dest_range(opts, node_count) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    // 全宛先なら従来形式（ファイル名・manifest とも不変）
    let partial = dest_start != 0 || dest_end != node_count;
    println!(
        "data_version={data_version} nodes={node_count} dataDir={} outDir={} parallel={parallel} worker={worker_id}/{workers} dest={dest_start}..{dest_end}{} load={:.1}s",
        data_dir.display(),
        out_dir.display(),
        if partial { " (partial)" } else { "" },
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
    let want_range: (Option<usize>, Option<usize>) = if partial {
        (Some(dest_start), Some(dest_end))
    } else {
        (None, None)
    };
    for row in manifest.values() {
        let dv = row.get("dataVersion").and_then(|v| v.as_str()).unwrap_or("");
        if dv != data_version {
            eprintln!(
                "出力先に別 data_version のマニフェストがある: {dv} != {data_version}。出力先を data_version ごとに分けること: {}",
                out_dir.display()
            );
            return 2;
        }
        if row_dest_range(row) != want_range {
            eprintln!(
                "出力先に別宛先レンジのマニフェストがある: {:?} != {:?}。出力先を宛先レンジごとに分けること: {}",
                row_dest_range(row),
                want_range,
                out_dir.display()
            );
            return 2;
        }
    }
    let done: HashSet<usize> = selected
        .iter()
        .copied()
        .filter(|i| {
            is_complete(
                &out_dir,
                manifest.get(&(*i, want_range.0, want_range.1)),
                &data_version,
            )
        })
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
                let (results, ok_count, no_count, source_counts) = compute_origin_range(
                    &store,
                    origin_index,
                    &string_set,
                    &node_id_set,
                    dest_start,
                    dest_end,
                )?;
                if results.len() != dest_end - dest_start {
                    return Err(format!(
                        "宛先数がレンジ長と一致しない: {} != {}（シャードは書かない）",
                        results.len(),
                        dest_end - dest_start
                    ));
                }
                let data = encode_shard_range(&meta, origin_index, dest_start, &results)?;
                let name = if partial {
                    partial_shard_file_name(origin_index, dest_start, dest_end)
                } else {
                    shard_file_name(origin_index)
                };
                let tmp = out_dir.join(format!("{name}.tmp-{}-{tid}", std::process::id()));
                std::fs::write(&tmp, &data).map_err(|e| format!("shard write: {e}"))?;
                std::fs::rename(&tmp, out_dir.join(&name))
                    .map_err(|e| format!("shard rename: {e}"))?;
                let elapsed_ms = t0.elapsed().as_millis() as u64;
                let mut row = serde_json::json!({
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
                    "synthOpts": synth_opts_summary(),
                    "finishedAt": chrono_now_iso(),
                });
                if partial {
                    row["destStart"] = serde_json::json!(dest_start);
                    row["destEnd"] = serde_json::json!(dest_end);
                }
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
    eprintln!("{}", synth_stats_summary());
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

/// 部分シャード群を通常シャードへ統合する。
/// 入力は precompute の出力ディレクトリ群（artifact 展開先）。
/// 全宛先の行（従来形式）と部分シャードの行を混ぜてよい
/// （完了済み worker の再利用）。宛先総数と data_version は
/// in-dirs の meta.bin から読み、全 in-dir で meta.bin が
/// バイト一致することを要求する。flags / engineVersion が
/// 全行で一致しない場合は統合しない（混線防止）。
/// カバレッジ不足の起点は統合せず一覧を出し、終了コード 1
/// （--allow-incomplete で 0）。統合済み分は書く。
fn cmd_merge_shards(opts: &HashMap<String, String>, cli_flags: &HashSet<String>) -> i32 {
    let in_dirs: Vec<PathBuf> = match opts.get("in-dirs") {
        Some(v) => v
            .split(',')
            .map(|s| PathBuf::from(s.trim()))
            .filter(|p| !p.as_os_str().is_empty())
            .collect(),
        None => {
            eprintln!("--in-dirs dir1,dir2,... が必要");
            return 2;
        }
    };
    if in_dirs.is_empty() {
        eprintln!("--in-dirs が空");
        return 2;
    }
    let out_dir = PathBuf::from(
        opts.get("out-dir")
            .cloned()
            .unwrap_or_else(|| "merged-out".into()),
    );
    if in_dirs.iter().any(|d| d == &out_dir) {
        eprintln!("--out-dir は --in-dirs と別にすること");
        return 2;
    }
    let allow_incomplete = cli_flags.contains("allow-incomplete");
    let origin_filter: Option<HashSet<String>> = opts
        .get("origins")
        .map(|v| v.split(',').map(|s| s.trim().to_string()).collect());

    // meta.bin: 全 in-dir でバイト一致を要求（少なくとも1つ必要）
    let mut meta_bytes: Option<Vec<u8>> = None;
    for dir in &in_dirs {
        match std::fs::read(dir.join("meta.bin")) {
            Ok(b) => match &meta_bytes {
                None => meta_bytes = Some(b),
                Some(prev) if *prev != b => {
                    eprintln!("meta.bin が in-dir 間で一致しない: {}", dir.display());
                    return 2;
                }
                _ => {}
            },
            Err(_) => {}
        }
    }
    let meta_bytes = match meta_bytes {
        Some(b) => b,
        None => {
            eprintln!("in-dirs のどこにも meta.bin が無い（宛先総数が分からない）");
            return 2;
        }
    };
    let (meta_dv, node_count) = match parse_meta_header(&meta_bytes) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("meta.bin 解析失敗: {e}");
            return 2;
        }
    };

    // manifest 行を起点ごとに集める。同一 (起点, レンジ) の重複は
    // シャードがバイト一致する場合のみ許す（artifact 再取得等）。
    struct Part {
        dest_start: usize,
        dest_end: usize,
        bytes: Vec<u8>,
        row: serde_json::Value,
    }
    let mut by_origin: HashMap<usize, Vec<Part>> = HashMap::new();
    let mut origin_ids: HashMap<usize, String> = HashMap::new();
    let mut global_flags: Option<String> = None;
    let mut global_engine: Option<String> = None;
    let mut global_synth_opts: Option<String> = None;
    for dir in &in_dirs {
        let manifest = read_manifests(dir);
        if manifest.is_empty() {
            eprintln!("manifest が無い: {}", dir.display());
            return 2;
        }
        for ((origin_index, ds, de), row) in manifest {
            let origin_id = row
                .get("originId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if let Some(filter) = &origin_filter {
                if !filter.contains(&origin_id) {
                    continue;
                }
            }
            if row.get("dataVersion").and_then(|v| v.as_str()) != Some(meta_dv.as_str()) {
                eprintln!(
                    "dataVersion 不一致: {origin_id} {:?} != meta {meta_dv}",
                    row.get("dataVersion")
                );
                return 2;
            }
            if row.get("format").and_then(|v| v.as_str()) != Some("bin") {
                eprintln!("format が bin でない: {origin_id}");
                return 2;
            }
            let row_flags = row
                .get("flags")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            match &global_flags {
                None => global_flags = Some(row_flags),
                Some(f) if *f != row_flags => {
                    eprintln!("flags が混在している: {origin_id} {row_flags} != {f}");
                    return 2;
                }
                _ => {}
            }
            let row_engine = row
                .get("engineVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            match &global_engine {
                None => global_engine = Some(row_engine),
                Some(e) if *e != row_engine => {
                    eprintln!("engineVersion が混在している: {origin_id} {row_engine} != {e}");
                    return 2;
                }
                _ => {}
            }
            let row_synth_opts = row
                .get("synthOpts")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            match &global_synth_opts {
                None => global_synth_opts = Some(row_synth_opts),
                Some(o) if *o != row_synth_opts => {
                    eprintln!("synthOpts が混在している: {origin_id} {row_synth_opts} != {o}");
                    return 2;
                }
                _ => {}
            }
            match origin_ids.get(&origin_index) {
                None => {
                    origin_ids.insert(origin_index, origin_id.clone());
                }
                Some(prev) if *prev != origin_id => {
                    eprintln!("originIndex {origin_index} に別 originId が混在: {prev} / {origin_id}");
                    return 2;
                }
                _ => {}
            }
            let dest_start = ds.unwrap_or(0);
            let dest_end = de.unwrap_or(node_count);
            if dest_start >= dest_end || dest_end > node_count {
                eprintln!("宛先レンジが不正: {origin_id} {dest_start}..{dest_end} (nodes={node_count})");
                return 2;
            }
            let file = match row.get("file").and_then(|v| v.as_str()) {
                Some(f) => f.to_string(),
                None => {
                    eprintln!("manifest に file が無い: {origin_id}");
                    return 2;
                }
            };
            let bytes = match std::fs::read(dir.join(&file)) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("シャード読み込み失敗: {}/{file}: {e}", dir.display());
                    return 2;
                }
            };
            if row.get("bytes").and_then(|v| v.as_u64()) != Some(bytes.len() as u64) {
                eprintln!("manifest bytes と実ファイルが一致しない: {origin_id} {file}");
                return 2;
            }
            match parse_shard(&bytes) {
                Ok(parsed) => {
                    if parsed.origin_index != origin_index {
                        eprintln!(
                            "シャード内 originIndex 不一致: {origin_id} {} != {origin_index}",
                            parsed.origin_index
                        );
                        return 2;
                    }
                    if parsed.data_version != meta_dv {
                        eprintln!("シャード内 dataVersion 不一致: {origin_id}");
                        return 2;
                    }
                    if parsed.records.len() != dest_end - dest_start {
                        eprintln!(
                            "シャード内 destCount 不一致: {origin_id} {} != レンジ長 {}",
                            parsed.records.len(),
                            dest_end - dest_start
                        );
                        return 2;
                    }
                }
                Err(e) => {
                    eprintln!("シャード解析失敗: {origin_id} {file}: {e}");
                    return 2;
                }
            }
            let ok = row.get("okCount").and_then(|v| v.as_u64()).unwrap_or(0);
            let no = row.get("noAnswerCount").and_then(|v| v.as_u64()).unwrap_or(0);
            if ok + no != ((dest_end - dest_start) * 5) as u64 {
                eprintln!(
                    "okCount+noAnswerCount が宛先数×5 と一致しない: {origin_id} {ok}+{no} != {}",
                    (dest_end - dest_start) * 5
                );
                return 2;
            }
            let parts = by_origin.entry(origin_index).or_default();
            if let Some(existing) = parts
                .iter()
                .find(|p| p.dest_start == dest_start && p.dest_end == dest_end)
            {
                if existing.bytes != bytes {
                    eprintln!(
                        "同一レンジの部分シャードが食い違う: {origin_id} {dest_start}..{dest_end}"
                    );
                    return 2;
                }
                continue; // バイト一致の重複は1つに畳む
            }
            parts.push(Part {
                dest_start,
                dest_end,
                bytes,
                row,
            });
        }
    }
    if by_origin.is_empty() {
        eprintln!("統合対象の起点が無い");
        return 2;
    }
    if let Err(e) = std::fs::create_dir_all(&out_dir) {
        eprintln!("out-dir 作成失敗: {e}");
        return 1;
    }
    {
        let tmp = out_dir.join(format!("meta.bin.tmp-{}", std::process::id()));
        if std::fs::write(&tmp, &meta_bytes).is_err()
            || std::fs::rename(&tmp, out_dir.join("meta.bin")).is_err()
        {
            eprintln!("meta.bin 書き込み失敗");
            return 1;
        }
    }

    let mut origin_indices: Vec<usize> = by_origin.keys().copied().collect();
    origin_indices.sort_unstable();
    let mut merged_rows: Vec<String> = Vec::new();
    let mut incomplete: Vec<String> = Vec::new();
    if let Some(filter) = &origin_filter {
        let found: HashSet<&String> = origin_ids.values().collect();
        for id in filter {
            if !found.contains(id) {
                incomplete.push(format!("{id}: manifest に無い"));
            }
        }
    }
    for origin_index in origin_indices {
        let origin_id = origin_ids[&origin_index].clone();
        let parts = &by_origin[&origin_index];
        let part_refs: Vec<(usize, &[u8])> = parts
            .iter()
            .map(|p| (p.dest_start, p.bytes.as_slice()))
            .collect();
        let merged = match merge_shard_parts(&part_refs, node_count) {
            Ok(m) => m,
            Err(e) => {
                let ranges: Vec<String> = parts
                    .iter()
                    .map(|p| format!("{}..{}", p.dest_start, p.dest_end))
                    .collect();
                incomplete.push(format!("{origin_id} (idx={origin_index}): {e} [{}]", ranges.join(",")));
                continue;
            }
        };
        let name = shard_file_name(origin_index);
        let tmp = out_dir.join(format!("{name}.tmp-{}", std::process::id()));
        if std::fs::write(&tmp, &merged).is_err()
            || std::fs::rename(&tmp, out_dir.join(&name)).is_err()
        {
            eprintln!("シャード書き込み失敗: {name}");
            return 1;
        }
        let mut ok_count = 0u64;
        let mut no_count = 0u64;
        let mut elapsed_ms = 0u64;
        let mut source_counts: HashMap<String, u64> = HashMap::new();
        for p in parts {
            ok_count += p.row.get("okCount").and_then(|v| v.as_u64()).unwrap_or(0);
            no_count += p
                .row
                .get("noAnswerCount")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            elapsed_ms += p.row.get("elapsedMs").and_then(|v| v.as_u64()).unwrap_or(0);
            if let Some(sc) = p.row.get("sourceCounts").and_then(|v| v.as_object()) {
                for (k, v) in sc {
                    *source_counts.entry(k.clone()).or_insert(0) += v.as_u64().unwrap_or(0);
                }
            }
        }
        let row = serde_json::json!({
            "originIndex": origin_index,
            "originId": origin_id,
            "file": name,
            "format": "bin",
            "bytes": merged.len(),
            "okCount": ok_count,
            "noAnswerCount": no_count,
            "sourceCounts": source_counts,
            "elapsedMs": elapsed_ms,
            "dataVersion": meta_dv,
            "engineVersion": global_engine.clone().unwrap_or_default(),
            "flags": global_flags.clone().unwrap_or_default(),
            "synthOpts": global_synth_opts.clone().unwrap_or_default(),
            "finishedAt": chrono_now_iso(),
            "mergedFromParts": parts.len(),
        });
        merged_rows.push(row.to_string());
    }
    let manifest_path = out_dir.join("manifest-merged.jsonl");
    let tmp = out_dir.join(format!("manifest-merged.jsonl.tmp-{}", std::process::id()));
    let text = merged_rows.join("\n") + if merged_rows.is_empty() { "" } else { "\n" };
    if std::fs::write(&tmp, text).is_err() || std::fs::rename(&tmp, &manifest_path).is_err() {
        eprintln!("manifest-merged.jsonl 書き込み失敗");
        return 1;
    }
    println!(
        "merge-shards: 統合 {} 起点 / 不完全 {} 起点 (nodes={node_count} data_version={meta_dv} out={})",
        merged_rows.len(),
        incomplete.len(),
        out_dir.display()
    );
    for line in &incomplete {
        eprintln!("不完全: {line}");
    }
    if incomplete.is_empty() || allow_incomplete {
        0
    } else {
        1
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
    // --dest-range A:B / --dest-worker-id/--dest-workers で宛先を絞れる
    // （重い起点の部分実測・フラグ切り分け用）。--limit-dests と併用不可。
    let node_count = store.meta.nodes.len();
    let (dest_start, dest_end) = if opts.contains_key("dest-range")
        || opts.contains_key("dest-workers")
        || opts.contains_key("dest-worker-id")
    {
        if opts.contains_key("limit-dests") {
            eprintln!("--limit-dests と宛先レンジ指定は併用できない");
            return 2;
        }
        match resolve_dest_range(opts, node_count) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("{e}");
                return 2;
            }
        }
    } else {
        (0, limit_dests.min(node_count))
    };
    let t0 = Instant::now();
    match compute_origin_range(
        &store,
        origin_index,
        &string_set,
        &node_id_set,
        dest_start,
        dest_end,
    ) {
        Ok((results, ok, no, sources)) => {
            let elapsed = t0.elapsed().as_secs_f64();
            let shard = encode_shard_range(&meta, origin_index, dest_start, &results).unwrap();
            println!(
                "bench-origin {origin_id} idx={origin_index} dest={dest_start}..{dest_end} ({}) ok={ok} no={no} sources={sources:?} shard={} bytes elapsed={elapsed:.2}s",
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
    apply_synth_opts(opts);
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
    // 同一ODの車種違いは同じワーカーで連続計算する。車種共通化
    // （合成救済の中継点共有）と部分区間キャッシュの局所性を
    // 上げるため。出力順は入力順のまま。
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut group_index: HashMap<(String, String), usize> = HashMap::new();
    for (idx, (from, to, _)) in queries.iter().enumerate() {
        match group_index.get(&(from.clone(), to.clone())) {
            Some(&gi) => groups[gi].push(idx),
            None => {
                group_index.insert((from.clone(), to.clone()), groups.len());
                groups.push(vec![idx]);
            }
        }
    }
    let queries = Arc::new(queries);
    let groups = Arc::new(groups);
    let next = Arc::new(AtomicUsize::new(0));
    let results: Arc<std::sync::Mutex<Vec<Option<String>>>> =
        Arc::new(std::sync::Mutex::new(vec![None; queries.len()]));
    let t0 = Instant::now();
    let mut handles = Vec::new();
    for _ in 0..parallel {
        let store = Arc::clone(&store);
        let queries = Arc::clone(&queries);
        let groups = Arc::clone(&groups);
        let next = Arc::clone(&next);
        let results = Arc::clone(&results);
        handles.push(std::thread::spawn(move || loop {
            let gi = next.fetch_add(1, Ordering::SeqCst);
            if gi >= groups.len() {
                break;
            }
            for &idx in &groups[gi] {
                let (from, to, vc) = &queries[idx];
                let result = get_fare(&store, store.graph.as_ref(), from, to, *vc);
                let mut row = fare_result_json(&result);
                row["from"] = serde_json::json!(from);
                row["to"] = serde_json::json!(to);
                row["class"] = serde_json::json!(vc.name());
                results.lock().unwrap()[idx] = Some(row.to_string());
            }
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
    eprintln!("{}", synth_stats_summary());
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
        eprintln!("usage: rsfare <precompute|merge-shards|verify-vectors|bench-origin|fare|fare-batch> [options] [--flags name=on,other=off]");
        std::process::exit(2);
    }
    let (positional, opts, cli_flags) = parse_args(&args[1..]);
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
        "merge-shards" => cmd_merge_shards(&opts, &cli_flags),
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

#[cfg(test)]
mod dest_range_tests {
    use super::*;

    fn opts(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn default_and_single_worker_are_full() {
        assert_eq!(resolve_dest_range(&opts(&[]), 2685).unwrap(), (0, 2685));
        assert_eq!(
            resolve_dest_range(&opts(&[("dest-workers", "1"), ("dest-worker-id", "0")]), 2685)
                .unwrap(),
            (0, 2685)
        );
    }

    #[test]
    fn workers_partition_covers_without_gap() {
        for n in [2usize, 4, 8, 16, 7] {
            let mut expect = 0;
            for i in 0..n {
                let (s, e) = resolve_dest_range(
                    &opts(&[
                        ("dest-workers", &n.to_string()),
                        ("dest-worker-id", &i.to_string()),
                    ]),
                    2685,
                )
                .unwrap();
                assert_eq!(s, expect, "n={n} i={i} に隙間/重なり");
                assert!(e > s);
                expect = e;
            }
            assert_eq!(expect, 2685);
        }
    }

    #[test]
    fn range_and_invalid_specs() {
        assert_eq!(
            resolve_dest_range(&opts(&[("dest-range", "100:200")]), 2685).unwrap(),
            (100, 200)
        );
        assert!(resolve_dest_range(&opts(&[("dest-range", "200:100")]), 2685).is_err());
        assert!(resolve_dest_range(&opts(&[("dest-range", "0:2686")]), 2685).is_err());
        assert!(resolve_dest_range(&opts(&[("dest-range", "0-100")]), 2685).is_err());
        assert!(resolve_dest_range(
            &opts(&[("dest-range", "0:100"), ("dest-workers", "2")]),
            2685
        )
        .is_err());
        assert!(resolve_dest_range(
            &opts(&[("dest-workers", "4"), ("dest-worker-id", "4")]),
            2685
        )
        .is_err());
        assert!(resolve_dest_range(&opts(&[("dest-workers", "abc")]), 2685).is_err());
    }
}
