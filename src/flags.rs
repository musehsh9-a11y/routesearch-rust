// エンジン変更群のフラグ（立て直し段3、2026-12-28）。
//
// 目的: 2026-12-27〜28 に入った変更群を個別に ON/OFF して
// ablation（全OFFで .70 と差分0か、1つずつ戻して差分を裁定）
// できるようにする。既定は現行 72g 挙動、ただし ETC優先のみ
// ユーザー決定で既定 OFF（通常優先）に戻した。
//
// フラグ一覧（環境変数 RSFARE_FLAG_<大文字名>、または CLI
// `--flags name=on,other=off`。CLI が環境変数より優先。
// `all=on` / `all=off` で一括指定でき、後ろの指定が勝つ）:
//
//   etc_priority    既定 OFF
//     経路選択基準。ON: ETC→通常→距離（7e194d8）。
//     OFF: 7e194d8 以前の通常優先の意味論に各比較箇所で戻す
//     （leg/ゲートウェイ/compose は通常スロットのみ、
//     kv対composition は通常→ETC、代理コストは現金単価、
//     P3ゲートは通常が厳密に安いこと、等。fare.rs 参照）。
//   dir_verdict     既定 ON
//     方向判定3値化（4ae05b5: 強い証拠・支線型一般則・
//     fallthrough廃止・経路全体の方向違反検査）。
//     OFF: peer符号→経路中の同路線符号→無条件可（旧
//     fallthrough）の端点判定に戻し、強い証拠（射影等）と
//     経路全体検査（折り返し・跳躍展開）を使わない。
//     ただし leg 符号保持など候補生成側の構造は残るため、
//     旧エンジンと完全同一にはならない（近似）。
//   structural_guard 既定 ON
//     射影guard＋構造規則A/B（bad0fe7）。
//     OFF: 射影の区間長・外挿範囲guardと構造規則A/Bを外す。
//   route_positions 既定 ON
//     ノード×路線位置表 M:route_positions（af68d76、data72g）。
//     OFF: 位置表を読まず射影等の従来証拠のみで判定する
//     （データ側の表自体は残る）。
//   final_rescue    既定 ON
//     banned再試行の最終段救済＋範囲絞り込み
//     （f0f863b＋86fd497）。救済は通常探索（leg /
//     composition / kv初期チェーン）が全て無回答のときにだけ
//     呼び、既存回答を救済結果で置換しない構造。
//     OFF: banned再試行を一切しない（通常探索のみ）。
//     注意: .70 当時は fallback=true 時のみ再試行していたため、
//     OFF は .70 と完全同一ではない。
//   physical_check  既定 ON
//     全段の物理検査（f0f863b＋86fd497 restricted_pair）。
//     OFF: 再訪・即時Uターン・ns区間・restricted_pair の
//     検査を外す。
//   weakscan_contiguous 既定 ON
//     弱い証拠スキャンを端点から同路線・同group連続区間に限定
//     （E条件）。OFF: 経路全体を走査する従来判定（D条件）。
//     all=on/off の対象外（ablation意味論を変えない）。
//   candidate_pool_fix 既定 OFF
//     候補生成側対処（測定用）。救済段の再試行候補を集めて
//     fare_key最安を選ぶ。all= の対象外。
//   normal_pool_fix 既定 OFF
//     「候補は比較して選ぶ」原則を通常段へ広げる対処（測定用）。
//     compose/kv_chain のモード間・段間の最初勝ちをやめ、
//     fare_key（通常→ETC→距離、nullはINF）で比較して選ぶ。
//     all= の対象外。
//   slot_null_avoid 既定 OFF
//     選択キーで深夜・休日枠の null を劣後させる対処（測定用）。
//     主スロットは1,000円帯（切り上げ）で比べ、帯内では
//     深夜・休日 null 数が少ない候補を優先し、その後に主スロット
//     実額・次スロット・距離で比べる。主スロット優先は維持し、
//     帯を跨ぐ主スロット差では null 回避を優先しない。all= 対象外。
//   rescue_compare 既定 OFF
//     通常段に回答があっても救済段（banned再試行 kv_chain）の
//     候補を生成し、通常段回答と比較して選ぶ対処（測定用）。
//     再試行上限6回は不変。all= の対象外。
//   detour_guard_revived 既定 OFF
//     弱スキャン連続限定で復活した候補（端点判定が連続限定では
//     Unknown、全経路走査では Violation）に限り、回答距離が
//     直線距離の2倍以上かつ差50km以上なら無回答にする対処
//     （測定用）。一般候補には適用しない。all= の対象外。
//   portal_violation_fix 既定 OFF
//     禁止側ポータル跳躍の物理不可能判定（測定用）。all= の対象外。
//   rule_a_twin     既定 OFF
//     規則A代替案1（測定用、flip_trace）。展開後に0km・route空の
//     双子辺で結ばれたノード群を同一視して再訪判定する。
//     all= の対象外。
//   twin_ban        既定 OFF
//     双子同時ban（測定用、flip_trace）。救済再試行のban辺終点を
//     双子群で同一視し双子表記の辺も同時に禁止する。
//     all= の対象外。
//   tie_rescue      既定 OFF
//     同点正規化の救済段限定（測定用）。救済banned再試行の
//     kv_explore heap同点を (dist, ノード, 状態) の決定的順序で
//     処理する。通常段・初期チェーンには掛けない。
//     all= の対象外。
//   detour_compare  既定 OFF
//     P5大回り合成比較（千葉東型）。グラフ解が比>2.5かつ
//     超過>60kmかつ両端ポータル近接50kmで同一ネットのとき、
//     同一グラフ成分のポータル合成を評価し、通常料金・距離とも
//     厳密に小さく端点方向が確定OKの場合のみ採用。all= 対象外。
//   terminal_portal_strict 既定 OFF
//     終端ポータル跳躍の厳格化（2026-12-31 千葉東→東京是正）。
//     方向制限のある端点で最初/最後の hop がポータル双子・別路線
//     跳躍の場合、射影符号で確定OKでなければ Violation とする
//     （Unknown 素通り解消）。all= 対象外。
//   leg_union       既定 OFF
//     leg候補和集合（2026-12-31 山田24・値上げ561是正）。候補
//     生成枠拡大＋禁止辺再生成で南/北回り両保持し、候補ごとに
//     restricted pair・方向・物理検査を通して通常料金で比較。
//     P5比較合成の予算拡大・直接グラフleg除外も含む。all= 対象外。
//   no_answer_rescue 既定 OFF
//     無回答救済（2026-12-31 山田24是正）。通常探索が全て
//     無回答の場合のみ中継合成を試し、既存回答は変えない。
//     all= 対象外。
//   endpoint_portal_block 既定 OFF
//     端点ポータル跳躍の明示禁止（2026-12-31 狩場・小田原西・
//     小牧是正）。データの entry/exit_blocked_hops（ノードID or
//     路線IDの列）が旅程端点直後の hop 列と前方一致したら
//     Violation。中間JCT通過には効かない。all= 対象外。
//   lawler          既定 ON
//     Yen法の Lawler 改良（6844d73、spur開始位置の繰上げ）。
//     OFF: 古典的 Yen（毎回 spur を先頭から）。
//     その他の高速化（27dc313/6844d73 の Fx化・intern・
//     evict・LegEvaluator共有・LTO等）は出力不変前提だが
//     証明済み不変ではなく、フラグでは切れない。
//
// スロット生成（深夜・休日スロット補完等）はデータ側の変更で
// エンジンフラグの対象外。

use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Flags {
    pub etc_priority: bool,
    pub dir_verdict: bool,
    pub structural_guard: bool,
    pub route_positions: bool,
    pub final_rescue: bool,
    pub physical_check: bool,
    pub lawler: bool,
    pub weakscan_contiguous: bool,
    pub candidate_pool_fix: bool,
    pub normal_pool_fix: bool,
    pub slot_null_avoid: bool,
    pub rescue_compare: bool,
    pub detour_guard_revived: bool,
    pub portal_violation_fix: bool,
    pub rule_a_twin: bool,
    pub twin_ban: bool,
    pub tie_rescue: bool,
    pub detour_compare: bool,
    pub terminal_portal_strict: bool,
    pub leg_union: bool,
    pub no_answer_rescue: bool,
    pub endpoint_portal_block: bool,
}

impl Default for Flags {
    fn default() -> Self {
        Flags {
            // ユーザー決定（2026-12-28）: ETC優先を外し通常優先。
            etc_priority: false,
            dir_verdict: true,
            structural_guard: true,
            route_positions: true,
            final_rescue: true,
            physical_check: true,
            lawler: true,
            // 弱スキャン連続限定（E条件）。OFFで従来の全経路走査（D条件）。
            weakscan_contiguous: true,
            // 候補生成側対処（測定用、既定OFF）。
            candidate_pool_fix: false,
            normal_pool_fix: false,
            slot_null_avoid: false,
            rescue_compare: false,
            detour_guard_revived: false,
            portal_violation_fix: false,
            // 規則A双子同一視・双子同時ban・救済段同点正規化
            // （いずれも測定用、既定OFF）。
            rule_a_twin: false,
            twin_ban: false,
            tie_rescue: false,
            // P5大回り合成比較（測定用、既定OFF）。
            detour_compare: false,
            terminal_portal_strict: false,
            leg_union: false,
            no_answer_rescue: false,
            endpoint_portal_block: false,
        }
    }
}

/// (名前, 環境変数名) の一覧。summary の並びもこの順。
pub const FLAG_NAMES: [(&str, &str); 22] = [
    ("etc_priority", "RSFARE_FLAG_ETC_PRIORITY"),
    ("dir_verdict", "RSFARE_FLAG_DIR_VERDICT"),
    ("structural_guard", "RSFARE_FLAG_STRUCTURAL_GUARD"),
    ("route_positions", "RSFARE_FLAG_ROUTE_POSITIONS"),
    ("final_rescue", "RSFARE_FLAG_FINAL_RESCUE"),
    ("physical_check", "RSFARE_FLAG_PHYSICAL_CHECK"),
    ("lawler", "RSFARE_FLAG_LAWLER"),
    ("weakscan_contiguous", "RSFARE_FLAG_WEAKSCAN_CONTIGUOUS"),
    ("candidate_pool_fix", "RSFARE_FLAG_CANDIDATE_POOL_FIX"),
    ("normal_pool_fix", "RSFARE_FLAG_NORMAL_POOL_FIX"),
    ("slot_null_avoid", "RSFARE_FLAG_SLOT_NULL_AVOID"),
    ("rescue_compare", "RSFARE_FLAG_RESCUE_COMPARE"),
    ("detour_guard_revived", "RSFARE_FLAG_DETOUR_GUARD_REVIVED"),
    ("portal_violation_fix", "RSFARE_FLAG_PORTAL_VIOLATION_FIX"),
    ("rule_a_twin", "RSFARE_FLAG_RULE_A_TWIN"),
    ("twin_ban", "RSFARE_FLAG_TWIN_BAN"),
    ("tie_rescue", "RSFARE_FLAG_TIE_RESCUE"),
    ("detour_compare", "RSFARE_FLAG_DETOUR_COMPARE"),
    ("terminal_portal_strict", "RSFARE_FLAG_TERMINAL_PORTAL_STRICT"),
    ("leg_union", "RSFARE_FLAG_LEG_UNION"),
    ("no_answer_rescue", "RSFARE_FLAG_NO_ANSWER_RESCUE"),
    ("endpoint_portal_block", "RSFARE_FLAG_ENDPOINT_PORTAL_BLOCK"),
];

impl Flags {
    fn set(&mut self, name: &str, value: bool) -> Result<(), String> {
        match name {
            "etc_priority" => self.etc_priority = value,
            "dir_verdict" => self.dir_verdict = value,
            "structural_guard" => self.structural_guard = value,
            "route_positions" => self.route_positions = value,
            "final_rescue" => self.final_rescue = value,
            "physical_check" => self.physical_check = value,
            "lawler" => self.lawler = value,
            "weakscan_contiguous" => self.weakscan_contiguous = value,
            "candidate_pool_fix" => self.candidate_pool_fix = value,
            "normal_pool_fix" => self.normal_pool_fix = value,
            "slot_null_avoid" => self.slot_null_avoid = value,
            "rescue_compare" => self.rescue_compare = value,
            "detour_guard_revived" => self.detour_guard_revived = value,
            "portal_violation_fix" => self.portal_violation_fix = value,
            "rule_a_twin" => self.rule_a_twin = value,
            "twin_ban" => self.twin_ban = value,
            "tie_rescue" => self.tie_rescue = value,
            "detour_compare" => self.detour_compare = value,
            "terminal_portal_strict" => self.terminal_portal_strict = value,
            "leg_union" => self.leg_union = value,
            "no_answer_rescue" => self.no_answer_rescue = value,
            "endpoint_portal_block" => self.endpoint_portal_block = value,
            "all" => {
                self.etc_priority = value;
                self.dir_verdict = value;
                self.structural_guard = value;
                self.route_positions = value;
                self.final_rescue = value;
                self.physical_check = value;
                self.lawler = value;
            }
            other => return Err(format!("未知のフラグ名: {other}")),
        }
        Ok(())
    }

    fn get(&self, name: &str) -> bool {
        match name {
            "etc_priority" => self.etc_priority,
            "dir_verdict" => self.dir_verdict,
            "structural_guard" => self.structural_guard,
            "route_positions" => self.route_positions,
            "final_rescue" => self.final_rescue,
            "physical_check" => self.physical_check,
            "lawler" => self.lawler,
            "weakscan_contiguous" => self.weakscan_contiguous,
            "candidate_pool_fix" => self.candidate_pool_fix,
            "normal_pool_fix" => self.normal_pool_fix,
            "slot_null_avoid" => self.slot_null_avoid,
            "rescue_compare" => self.rescue_compare,
            "detour_guard_revived" => self.detour_guard_revived,
            "portal_violation_fix" => self.portal_violation_fix,
            "rule_a_twin" => self.rule_a_twin,
            "twin_ban" => self.twin_ban,
            "tie_rescue" => self.tie_rescue,
            "detour_compare" => self.detour_compare,
            "terminal_portal_strict" => self.terminal_portal_strict,
            "leg_union" => self.leg_union,
            "no_answer_rescue" => self.no_answer_rescue,
            "endpoint_portal_block" => self.endpoint_portal_block,
            _ => unreachable!("FLAG_NAMES 以外: {name}"),
        }
    }

    /// `etc_priority=0,dir_verdict=1,...` 形式。manifest 記録用。
    pub fn summary(&self) -> String {
        FLAG_NAMES
            .iter()
            .map(|(name, _)| format!("{name}={}", self.get(name) as u8))
            .collect::<Vec<_>>()
            .join(",")
    }

    /// `name=on,other=off` 形式の指定を適用する（後ろが勝つ）。
    pub fn apply_spec(&mut self, spec: &str) -> Result<(), String> {
        for part in spec.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let (name, value) = part
                .split_once('=')
                .ok_or_else(|| format!("フラグ指定は name=on|off 形式: {part}"))?;
            let value = parse_bool(value.trim())
                .ok_or_else(|| format!("フラグ値が不正（on/off/1/0/true/false）: {part}"))?;
            self.set(name.trim(), value)?;
        }
        Ok(())
    }

    fn from_env() -> Flags {
        let mut flags = Flags::default();
        for (name, env_name) in FLAG_NAMES {
            if let Ok(raw) = std::env::var(env_name) {
                match parse_bool(raw.trim()) {
                    Some(v) => flags.set(name, v).unwrap(),
                    // 不正値を黙って既定に倒すと ablation が静かに
                    // 狂うため、即座に落とす。
                    None => panic!("{env_name} の値が不正（on/off/1/0/true/false）: {raw}"),
                }
            }
        }
        flags
    }
}

fn parse_bool(s: &str) -> Option<bool> {
    match s.to_ascii_lowercase().as_str() {
        "1" | "on" | "true" | "yes" => Some(true),
        "0" | "off" | "false" | "no" => Some(false),
        _ => None,
    }
}

static FLAGS: OnceLock<Flags> = OnceLock::new();

/// プロセス共通のフラグ。初回呼び出し時に環境変数から確定する。
/// CLI `--flags` は [`set_cli_flags`] でこれより先に設定すること。
pub fn flags() -> &'static Flags {
    FLAGS.get_or_init(Flags::from_env)
}

/// CLI `--flags name=on,...` を適用する。環境変数の上に重ねる。
/// エンジンが既にフラグを確定した後では呼べない。
pub fn set_cli_flags(spec: &str) -> Result<(), String> {
    let mut flags = Flags::from_env();
    flags.apply_spec(spec)?;
    FLAGS
        .set(flags)
        .map_err(|_| "フラグは既に確定済み（CLI指定が遅すぎる）".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_72g_except_etc_priority_off() {
        let f = Flags::default();
        assert!(!f.etc_priority, "ETC優先は既定OFF（通常優先）");
        assert!(f.dir_verdict);
        assert!(f.structural_guard);
        assert!(f.route_positions);
        assert!(f.final_rescue);
        assert!(f.physical_check);
        assert!(f.lawler);
        assert!(f.weakscan_contiguous);
        assert!(!f.candidate_pool_fix);
        assert!(!f.normal_pool_fix);
        assert!(!f.slot_null_avoid);
        assert!(!f.rescue_compare);
        assert!(!f.detour_guard_revived);
        assert!(!f.portal_violation_fix);
        assert!(!f.rule_a_twin);
        assert!(!f.twin_ban);
        assert!(!f.tie_rescue);
        assert!(!f.detour_compare);
        assert!(!f.terminal_portal_strict);
        assert!(!f.leg_union);
        assert!(!f.no_answer_rescue);
    }

    #[test]
    fn spec_all_off_then_one_on() {
        let mut f = Flags::default();
        f.apply_spec("all=off,dir_verdict=on").unwrap();
        assert!(!f.etc_priority);
        assert!(f.dir_verdict);
        assert!(!f.final_rescue);
        assert!(!f.lawler);
        assert_eq!(
            f.summary(),
            "etc_priority=0,dir_verdict=1,structural_guard=0,route_positions=0,final_rescue=0,physical_check=0,lawler=0,weakscan_contiguous=1,candidate_pool_fix=0,normal_pool_fix=0,slot_null_avoid=0,rescue_compare=0,detour_guard_revived=0,portal_violation_fix=0,rule_a_twin=0,twin_ban=0,tie_rescue=0,detour_compare=0,terminal_portal_strict=0,leg_union=0,no_answer_rescue=0,endpoint_portal_block=0"
        );
    }

    #[test]
    fn spec_rejects_unknown_and_bad_value() {
        let mut f = Flags::default();
        assert!(f.apply_spec("nope=on").is_err());
        assert!(f.apply_spec("lawler=maybe").is_err());
        assert!(f.apply_spec("lawler").is_err());
    }
}
