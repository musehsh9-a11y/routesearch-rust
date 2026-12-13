// engine.ts の移植（数値規則は TS/Python と同一。f64 = JS double）
use crate::types::{RateClass, Segment, VehicleClass};

/// RATES[cls][vehicle]。cls 順: normal/near/b_section/special/kanmon/hannawa/okinawa
fn rates(cls: RateClass) -> [f64; 5] {
    match cls {
        RateClass::Normal => [19.68, 24.6, 29.52, 40.59, 67.65],
        RateClass::Near => [23.616, 29.52, 35.424, 48.708, 81.18],
        RateClass::BSection => [23.616, 29.52, 35.424, 48.708, 81.18],
        RateClass::Special => [31.488, 39.36, 47.232, 64.944, 108.24],
        RateClass::Kanmon => [51.2, 64.0, 76.8, 105.6, 176.0],
        RateClass::Hannawa => [31.488, 39.36, 47.232, 64.944, 108.24],
        RateClass::Okinawa => [16.784, 20.98, 25.176, 34.617, 57.695],
    }
}

pub const TAX: f64 = 1.1;
pub const TERMINAL: f64 = 150.0;

pub fn rate(cls: RateClass, vehicle: VehicleClass, etc: bool) -> f64 {
    let c = if etc
        && matches!(cls, RateClass::Special | RateClass::Kanmon | RateClass::Hannawa)
    {
        RateClass::Normal
    } else {
        cls
    };
    rates(c)[vehicle.idx()]
}

/// Python: int(x / 10 + 0.5) * 10 （x >= 0 前提）
pub fn round10(x: f64) -> f64 {
    (x / 10.0 + 0.5).floor() * 10.0
}

/// 逓減係数（standard のみ。本番・事前計算は standard）
pub fn taper(d: f64) -> f64 {
    if d <= 100.0 {
        return 1.0;
    }
    if d <= 200.0 {
        return 0.75 + 25.0 / d;
    }
    0.7 + 35.0 / d
}

pub struct SplitResult {
    pub d: f64,
    pub v: f64,
    pub v_disc: f64,
    pub v_near: f64,
}

pub fn split_segments(
    segments: &[Segment],
    vehicle: VehicleClass,
    etc: bool,
) -> SplitResult {
    let mut d = 0.0;
    let mut v = 0.0;
    let mut v_disc = 0.0;
    let mut v_near = 0.0;
    for seg in segments {
        let r = rate(seg.cls, vehicle, etc);
        d += seg.km;
        v += seg.km * r;
        if seg.cls == RateClass::Near {
            v_near += seg.km * r;
        } else {
            v_disc += seg.km * r;
        }
    }
    SplitResult { d, v, v_disc, v_near }
}

/// 通常料金（円）。taxCap=true、taper=standard 固定（呼び出し側は全てこの形）
pub fn base_fare(
    segments: &[Segment],
    vehicle: VehicleClass,
    etc: bool,
    terminal: f64,
) -> f64 {
    let s = split_segments(segments, vehicle, etc);
    if s.d <= 0.0 {
        return 0.0;
    }
    let amt = (taper(s.d) * s.v + terminal) * TAX;
    if amt > 10000.0 {
        return (amt / 100.0).floor() * 100.0;
    }
    round10(amt)
}

/// FIX40: 未丸めの税込額
pub fn base_fare_raw(
    segments: &[Segment],
    vehicle: VehicleClass,
    etc: bool,
    terminal: f64,
) -> f64 {
    let s = split_segments(segments, vehicle, etc);
    if s.d <= 0.0 {
        return 0.0;
    }
    (taper(s.d) * s.v + terminal) * TAX
}

/// FIX40: 合成総額への最終確定
pub fn round_final(tax_included_total: f64) -> f64 {
    if tax_included_total > 10000.0 {
        return (tax_included_total / 100.0).floor() * 100.0;
    }
    round10(tax_included_total)
}

/// 深夜割引料金（主モデル "capped" のみ移植。unrounded は takaidoMidnight が使う）
pub fn midnight_fare_capped(
    segments: &[Segment],
    vehicle: VehicleClass,
    terminal: f64,
) -> f64 {
    let s = split_segments(segments, vehicle, true);
    if s.d <= 0.0 {
        return 0.0;
    }
    round10(base_fare(segments, vehicle, true, terminal) * 0.7)
}

pub fn midnight_fare_unrounded(segments: &[Segment], vehicle: VehicleClass) -> f64 {
    let s = split_segments(segments, vehicle, true);
    if s.d <= 0.0 {
        return 0.0;
    }
    let amt = (taper(s.d) * s.v + TERMINAL) * TAX;
    round10(amt * 0.7)
}

/// 休日割引料金（ETC専用、軽・普通のみ）
pub fn holiday_fare(
    segments: &[Segment],
    vehicle: VehicleClass,
    terminal: f64,
) -> Option<f64> {
    if vehicle != VehicleClass::Light && vehicle != VehicleClass::Ordinary {
        return None;
    }
    let s = split_segments(segments, vehicle, true);
    if s.d <= 0.0 {
        return Some(0.0);
    }
    let amt = (taper(s.d) * (s.v_disc * 0.7 + s.v_near) + terminal * 0.7) * TAX;
    Some(round10(amt))
}

// 高井戸-八王子特例
const TAKAIDO_ETC_FIXED: [f64; 5] = [472.222, 574.074, 666.667, 953.704, 1574.074];
const TAKAIDO_CASH_FIXED: [f64; 5] = [759.293, 911.616, 1063.939, 1406.666, 2244.444];

pub fn takaido_split(segments: &[Segment]) -> Option<(f64, Vec<Segment>)> {
    let mut sec = 0.0;
    let mut rest: Vec<Segment> = Vec::new();
    for s in segments {
        let in_sec = match &s.route {
            Some(r) => {
                s.cls == RateClass::Near
                    && (&**r == "CHUO_FUJIYOSHIDA" || &**r == "CHUO")
            }
            None => false,
        };
        if in_sec {
            sec += s.km;
        } else {
            rest.push(s.clone());
        }
    }
    if sec <= 0.0 {
        return None;
    }
    Some((sec, rest))
}

fn pretax_amount(segments: &[Segment], vehicle: VehicleClass, etc: bool) -> f64 {
    let s = split_segments(segments, vehicle, etc);
    if s.d <= 0.0 {
        return 0.0;
    }
    taper(s.d) * s.v + TERMINAL
}

fn apply_tax(amt_pretax: f64) -> f64 {
    let amt = amt_pretax * TAX;
    if amt > 10000.0 {
        return (amt / 100.0).floor() * 100.0;
    }
    round10(amt)
}

pub fn takaido_normal(
    segments: &[Segment],
    vehicle: VehicleClass,
    etc: bool,
) -> Option<f64> {
    let (_, rest) = takaido_split(segments)?;
    if etc {
        let special =
            apply_tax(pretax_amount(&rest, vehicle, true) + TAKAIDO_ETC_FIXED[vehicle.idx()]);
        return Some(base_fare(segments, vehicle, true, TERMINAL).min(special));
    }
    Some(apply_tax(
        pretax_amount(&rest, vehicle, false) + TAKAIDO_CASH_FIXED[vehicle.idx()],
    ))
}

pub fn takaido_normal_raw(
    segments: &[Segment],
    vehicle: VehicleClass,
    etc: bool,
) -> Option<f64> {
    let (_, rest) = takaido_split(segments)?;
    if etc {
        let special =
            (pretax_amount(&rest, vehicle, true) + TAKAIDO_ETC_FIXED[vehicle.idx()]) * TAX;
        return Some(base_fare_raw(segments, vehicle, true, TERMINAL).min(special));
    }
    Some((pretax_amount(&rest, vehicle, false) + TAKAIDO_CASH_FIXED[vehicle.idx()]) * TAX)
}

pub fn takaido_midnight(segments: &[Segment], vehicle: VehicleClass) -> Option<f64> {
    let (_, rest) = takaido_split(segments)?;
    let special = round10(
        (pretax_amount(&rest, vehicle, true) + TAKAIDO_ETC_FIXED[vehicle.idx()]) * TAX * 0.7,
    );
    Some(midnight_fare_unrounded(segments, vehicle).min(special))
}

pub fn takaido_holiday(segments: &[Segment], vehicle: VehicleClass) -> Option<f64> {
    if vehicle != VehicleClass::Light && vehicle != VehicleClass::Ordinary {
        return None;
    }
    let (_, rest) = takaido_split(segments)?;
    let s = split_segments(&rest, vehicle, true);
    let rest_disc = if s.d > 0.0 {
        taper(s.d) * (s.v_disc * 0.7 + s.v_near) + TERMINAL * 0.7
    } else {
        0.0
    };
    let special = round10((rest_disc + TAKAIDO_ETC_FIXED[vehicle.idx()]) * TAX);
    match holiday_fare(segments, vehicle, TERMINAL) {
        Some(std) => Some(std.min(special)),
        None => Some(special),
    }
}
