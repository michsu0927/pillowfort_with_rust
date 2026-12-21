//! 星際牛仔 777 — core evaluator.
//!
//! Pure logic only: no IO, no DB. The server, the replay tool and the RTP
//! simulator all share this crate so a settled spin can always be recomputed
//! from its recorded grid + config version.

use rand::{Rng, SeedableRng};
use rand::rngs::StdRng;
use serde::{Deserialize, Serialize};

pub const BET_STEPS: [i64; 5] = [10, 25, 50, 100, 250];
pub const STARTING_CREDITS: i64 = 1000;
pub const REFILL_AMOUNT: i64 = 1000;
pub const RNG_ALGORITHM_VERSION: &str = "stdrng-chacha12-v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolId {
    Seven77,
    Ufo,
    Raygun,
    Hat,
    Star,
    Cactus,
    Horseshoe,
    Flask,
}

impl SymbolId {
    pub fn as_str(self) -> &'static str {
        match self {
            SymbolId::Seven77 => "seven77",
            SymbolId::Ufo => "ufo",
            SymbolId::Raygun => "raygun",
            SymbolId::Hat => "hat",
            SymbolId::Star => "star",
            SymbolId::Cactus => "cactus",
            SymbolId::Horseshoe => "horseshoe",
            SymbolId::Flask => "flask",
        }
    }
    pub fn from_str(s: &str) -> Option<Self> {
        SYMBOLS.iter().find(|d| d.id.as_str() == s).map(|d| d.id)
    }
    fn def(self) -> &'static SymbolDef {
        SYMBOLS.iter().find(|d| d.id == self).unwrap()
    }
}

pub struct SymbolDef {
    pub id: SymbolId,
    pub name_zh: &'static str,
    pub weight: u32,
    pub payout3: i64,
    pub is_western_gear: bool,
}

pub const SYMBOLS: &[SymbolDef] = &[
    SymbolDef { id: SymbolId::Seven77, name_zh: "霓虹 777", weight: 5, payout3: 50, is_western_gear: false },
    SymbolDef { id: SymbolId::Ufo, name_zh: "外星飛碟", weight: 7, payout3: 25, is_western_gear: false },
    SymbolDef { id: SymbolId::Raygun, name_zh: "電漿左輪", weight: 9, payout3: 18, is_western_gear: false },
    SymbolDef { id: SymbolId::Hat, name_zh: "霓虹牛仔帽", weight: 12, payout3: 12, is_western_gear: true },
    SymbolDef { id: SymbolId::Star, name_zh: "警長星章", weight: 13, payout3: 10, is_western_gear: true },
    SymbolDef { id: SymbolId::Cactus, name_zh: "霓虹仙人掌", weight: 16, payout3: 6, is_western_gear: false },
    SymbolDef { id: SymbolId::Horseshoe, name_zh: "幸運馬蹄鐵", weight: 18, payout3: 5, is_western_gear: true },
    SymbolDef { id: SymbolId::Flask, name_zh: "電漿酒壺", weight: 20, payout3: 4, is_western_gear: false },
];

/// Paylines as [row on reel0, row on reel1, row on reel2].
pub const PAYLINES: [(&str, [usize; 3]); 5] = [
    ("中橫線", [1, 1, 1]),
    ("上橫線", [0, 0, 0]),
    ("下橫線", [2, 2, 2]),
    ("斜線 ↘", [0, 1, 2]),
    ("斜線 ↗", [2, 1, 0]),
];

/// Versioned RTP configuration. A spin records the config version it was
/// settled with; changing RTP means adding a new version, never editing one
/// that settled spins already reference.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RtpConfig {
    pub version: i64,
    /// Line payouts are `bet * multiplier / line_payout_divisor` (rounded).
    /// The original frontend paid the full bet on every line (divisor 1),
    /// which produced ~401% RTP; divisor 4 is the main rebalance lever.
    pub line_payout_divisor: i64,
    pub seven_pair_multiplier: i64,
    pub western_mix_multiplier: i64,
    /// Scatter payout as a multiple of the total bet (2+ UFO anywhere).
    pub scatter_multiplier: i64,
    pub surge_gain_base: i64,
    pub surge_gain_per_ufo: i64,
    pub surge_gain_per_raygun: i64,
    /// Random surge chance on a winning spin, in basis points.
    pub surge_random_bps: u32,
    pub surge_ufo_auto: bool,
    pub surge_multipliers: [i64; 3],
}

impl RtpConfig {
    /// Balanced casual config. Simulated RTP ≈ 98% (see `simulate` test).
    pub fn v1() -> Self {
        Self {
            version: 1,
            line_payout_divisor: 4,
            seven_pair_multiplier: 5,
            western_mix_multiplier: 2,
            scatter_multiplier: 1,
            surge_gain_base: 8,
            surge_gain_per_ufo: 10,
            surge_gain_per_raygun: 5,
            surge_random_bps: 800,
            surge_ufo_auto: true,
            surge_multipliers: [2, 3, 5],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LineWin {
    pub line_index: usize,
    pub line_name_zh: String,
    pub symbol_id: String,
    pub match_count: u32,
    pub multiplier: i64,
    pub payout: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpinOutcome {
    /// grid[reel][row]
    pub grid: [[SymbolId; 3]; 3],
    pub line_wins: Vec<LineWin>,
    pub scatter_win: i64,
    pub scatter_ufo_count: u32,
    pub base_total_win: i64,
    pub surge_triggered: bool,
    pub surge_multiplier: i64,
    pub final_total_win: i64,
    pub is_jackpot: bool,
    pub has_anticipation: bool,
    pub surge_charge_before: i64,
    pub surge_charge_after: i64,
}

fn pick_weighted<R: Rng>(rng: &mut R) -> SymbolId {
    let total: u32 = SYMBOLS.iter().map(|s| s.weight).sum();
    let mut r = rng.random_range(0..total);
    for sym in SYMBOLS {
        if r < sym.weight {
            return sym.id;
        }
        r -= sym.weight;
    }
    SymbolId::Flask
}

/// Draw order is part of the replay contract: reel-major grid (9 draws),
/// then the surge trigger roll, then the surge multiplier roll. Changing
/// the order or the RNG requires a new RNG_ALGORITHM_VERSION.
pub fn spin_with_rng<R: Rng>(
    config: &RtpConfig,
    bet: i64,
    surge_charge: i64,
    rng: &mut R,
) -> SpinOutcome {
    let mut grid = [[SymbolId::Flask; 3]; 3];
    for reel in grid.iter_mut() {
        for cell in reel.iter_mut() {
            *cell = pick_weighted(rng);
        }
    }
    let trigger_roll: u32 = rng.random_range(0..10_000);
    let multiplier_roll: u32 = rng.random_range(0..10_000);
    evaluate(config, bet, surge_charge, grid, trigger_roll, multiplier_roll)
}

/// Deterministic spin from a stored 32-byte seed (RNG replay / audit).
pub fn spin_from_seed(
    config: &RtpConfig,
    bet: i64,
    surge_charge: i64,
    seed: [u8; 32],
) -> SpinOutcome {
    let mut rng = StdRng::from_seed(seed);
    spin_with_rng(config, bet, surge_charge, &mut rng)
}

/// Pure payout evaluation from a known grid and recorded rolls.
/// This is what outcome replay uses; it must stay free of RNG and IO.
pub fn evaluate(
    config: &RtpConfig,
    bet: i64,
    surge_charge: i64,
    grid: [[SymbolId; 3]; 3],
    trigger_roll_bps: u32,
    multiplier_roll_bps: u32,
) -> SpinOutcome {
    let line_payout = |multiplier: i64| -> i64 {
        (bet * multiplier + config.line_payout_divisor / 2) / config.line_payout_divisor
    };

    let mut line_wins = Vec::new();
    let mut is_jackpot = false;
    for (i, (name, rows)) in PAYLINES.iter().enumerate() {
        let s = [grid[0][rows[0]], grid[1][rows[1]], grid[2][rows[2]]];
        if s[0] == s[1] && s[1] == s[2] {
            let mult = s[0].def().payout3;
            if s[0] == SymbolId::Seven77 {
                is_jackpot = true;
            }
            line_wins.push(LineWin {
                line_index: i,
                line_name_zh: name.to_string(),
                symbol_id: s[0].as_str().to_string(),
                match_count: 3,
                multiplier: mult,
                payout: line_payout(mult),
            });
            continue;
        }
        if s.iter().filter(|&&x| x == SymbolId::Seven77).count() == 2 {
            line_wins.push(LineWin {
                line_index: i,
                line_name_zh: name.to_string(),
                symbol_id: "seven77".to_string(),
                match_count: 2,
                multiplier: config.seven_pair_multiplier,
                payout: line_payout(config.seven_pair_multiplier),
            });
            continue;
        }
        if s.iter().all(|x| x.def().is_western_gear) {
            line_wins.push(LineWin {
                line_index: i,
                line_name_zh: name.to_string(),
                symbol_id: "western_mix".to_string(),
                match_count: 3,
                multiplier: config.western_mix_multiplier,
                payout: line_payout(config.western_mix_multiplier),
            });
        }
    }

    let flat: Vec<SymbolId> = grid.iter().flatten().copied().collect();
    let ufo_count = flat.iter().filter(|&&x| x == SymbolId::Ufo).count() as u32;
    let raygun_count = flat.iter().filter(|&&x| x == SymbolId::Raygun).count() as i64;
    let scatter_win = if ufo_count >= 2 {
        bet * config.scatter_multiplier
    } else {
        0
    };
    let base_total_win: i64 = line_wins.iter().map(|w| w.payout).sum::<i64>() + scatter_win;

    let gain = config.surge_gain_base
        + ufo_count as i64 * config.surge_gain_per_ufo
        + raygun_count * config.surge_gain_per_raygun;
    let mut surge_after = (surge_charge + gain).min(100);

    let mut surge_triggered = false;
    let mut surge_multiplier = 1;
    if base_total_win > 0
        && (surge_after >= 100
            || (config.surge_ufo_auto && ufo_count >= 2)
            || trigger_roll_bps < config.surge_random_bps)
    {
        surge_triggered = true;
        surge_multiplier = if multiplier_roll_bps < 5500 {
            config.surge_multipliers[0]
        } else if multiplier_roll_bps < 8500 {
            config.surge_multipliers[1]
        } else {
            config.surge_multipliers[2]
        };
        surge_after = 0;
    }

    let has_anticipation = PAYLINES.iter().any(|(_, rows)| {
        let a = grid[0][rows[0]];
        let b = grid[1][rows[1]];
        a == b && (a == SymbolId::Seven77 || a == SymbolId::Ufo)
    });

    SpinOutcome {
        grid,
        line_wins,
        scatter_win,
        scatter_ufo_count: ufo_count,
        base_total_win,
        surge_triggered,
        surge_multiplier,
        final_total_win: base_total_win * surge_multiplier,
        is_jackpot,
        has_anticipation,
        surge_charge_before: surge_charge,
        surge_charge_after: surge_after,
    }
}

pub struct SimReport {
    pub spins: u64,
    pub rtp: f64,
    pub hit_rate: f64,
    pub surge_rate: f64,
}

/// Monte Carlo RTP simulation with surge charge carried between spins.
pub fn simulate(config: &RtpConfig, bet: i64, spins: u64, seed: u64) -> SimReport {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut charge = 25;
    let (mut total_win, mut hits, mut surges) = (0i64, 0u64, 0u64);
    for _ in 0..spins {
        let out = spin_with_rng(config, bet, charge, &mut rng);
        charge = out.surge_charge_after;
        total_win += out.final_total_win;
        if out.base_total_win > 0 {
            hits += 1;
        }
        if out.surge_triggered {
            surges += 1;
        }
    }
    SimReport {
        spins,
        rtp: total_win as f64 / (bet as f64 * spins as f64),
        hit_rate: hits as f64 / spins as f64,
        surge_rate: surges as f64 / spins as f64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jackpot_line_pays() {
        let grid = [
            [SymbolId::Hat, SymbolId::Seven77, SymbolId::Cactus],
            [SymbolId::Star, SymbolId::Seven77, SymbolId::Horseshoe],
            [SymbolId::Raygun, SymbolId::Seven77, SymbolId::Flask],
        ];
        // trigger roll high => no random surge; charge low => no meter surge
        let out = evaluate(&RtpConfig::v1(), 100, 0, grid, 9999, 0);
        assert!(out.is_jackpot);
        // middle line 777: 100 * 50 / 4 = 1250
        assert!(out.line_wins.iter().any(|w| w.payout == 1250));
    }

    #[test]
    fn seed_replay_is_deterministic() {
        let seed = [7u8; 32];
        let a = spin_from_seed(&RtpConfig::v1(), 25, 25, seed);
        let b = spin_from_seed(&RtpConfig::v1(), 25, 25, seed);
        assert_eq!(a.grid, b.grid);
        assert_eq!(a.final_total_win, b.final_total_win);
    }

    #[test]
    fn rtp_v1_is_casual_range() {
        let report = simulate(&RtpConfig::v1(), 25, 200_000, 42);
        println!(
            "RTP {:.4} hit {:.4} surge {:.4}",
            report.rtp, report.hit_rate, report.surge_rate
        );
        assert!(report.rtp > 0.90 && report.rtp < 1.05, "rtp {}", report.rtp);
    }
}
