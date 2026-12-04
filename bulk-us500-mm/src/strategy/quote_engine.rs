use crate::config::{InventoryConfig, QuoteConfig};
use crate::marketdata::orderbook::TopOfBook;
use crate::protocol::types::MarketRules;

#[derive(Debug, Clone, Copy, Default)]
pub struct RefBasisState {
    pub ref_mid: Option<f64>,
    /// raw_basis_bps = (bulk_mid - xyz_mid) / xyz_mid * 10_000
    pub raw_basis_bps: f64,
    pub ema_basis_bps: f64,
    pub residual_bps: f64,
    pub healthy: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct InventoryState {
    /// 正多负空（合约张数）
    pub net_size: f64,
    pub avg_entry_px: f64,
    /// 当前净多头连续持有起始时间（Unix 纳秒）；空仓或空头时为 None
    pub long_held_since_ns: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DesiredQuote {
    pub is_buy: bool,
    pub price: f64,
    pub size: f64,
    pub reduce_only: bool,
}

#[derive(Debug, Clone, Default)]
pub struct HysteresisState {
    pub last_bid_px: Option<f64>,
    pub last_bid_sz: Option<f64>,
    pub last_ask_px: Option<f64>,
    pub last_ask_sz: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct QuoteDecision {
    pub bid_action: SideAction,
    pub ask_action: SideAction,
    pub reason: &'static str,
}

#[derive(Debug, Clone)]
pub enum SideAction {
    /// 保持现有挂单不动（未越过死区，省限频）
    Keep,
    /// 撤掉本侧所有挂单（门控/软上限暂停）
    CancelSide,
    /// 撤旧挂新（1–2 档）
    Replace(Vec<DesiredQuote>),
}

/// 纯函数报价器：零副作用、强校验永不交叉盘口
#[allow(clippy::too_many_arguments)]
pub fn compute_quotes(
    tob: &TopOfBook,
    ref_basis: &RefBasisState,
    inv: &InventoryState,
    rules: &MarketRules,
    hyst: &HysteresisState,
    q_cfg: &QuoteConfig,
    i_cfg: &InventoryConfig,
    now_ns: u64,
) -> (QuoteDecision, HysteresisState) {
    let mut next_hyst = hyst.clone();
    let net_notional = inv.net_size * tob.mid_px;
    let inv_ratio = (net_notional / i_cfg.hard_cap_usd).clamp(-1.5, 1.5);

    // 1. 点差门控：极窄盘口时暂停开新仓，仅允许减仓侧挂单
    let spread_ok = tob.spread_bps >= q_cfg.min_spread_bps;
    let mut allow_bid = spread_ok;
    let mut allow_ask = spread_ok;
    let mut bid_reduce_only = false;
    let mut ask_reduce_only = false;

    if !spread_ok {
        if inv.net_size < 0.0 {
            allow_bid = true;
            bid_reduce_only = true;
        } else if inv.net_size > 0.0 {
            allow_ask = true;
            ask_reduce_only = true;
        }
    }

    // 2. 70% 软上限单边保护：超限后只允许减仓侧报价
    if inv_ratio >= i_cfg.soft_cap_ratio {
        allow_bid = false;
        allow_ask = true;
        ask_reduce_only = true;
    } else if inv_ratio <= -i_cfg.soft_cap_ratio {
        allow_ask = false;
        allow_bid = true;
        bid_reduce_only = true;
    }

    // 3. 库存偏斜 + 多头持仓老化衰减（防 +0.125 bps/h 资金费侵蚀）
    let mut skew_bps = inv_ratio * i_cfg.base_skew_bps_at_full;
    if inv.net_size > 0.0 {
        if let Some(since_ns) = inv.long_held_since_ns {
            let held_secs = now_ns.saturating_sub(since_ns) / 1_000_000_000;
            if held_secs > i_cfg.long_aging_start_secs {
                let extra_mins = (held_secs - i_cfg.long_aging_start_secs) as f64 / 60.0;
                let aging_skew = (extra_mins * i_cfg.long_aging_skew_bps_per_min)
                    .min(i_cfg.long_aging_max_extra_skew_bps);
                skew_bps += aging_skew;
            }
        }
    }

    // 可选慢基差偏移（xyz 滞后于墙钟，仅作慢公允价微调）
    let basis_offset_bps = if ref_basis.healthy && q_cfg.ref_basis_skew_weight > 0.0 {
        -ref_basis.residual_bps * q_cfg.ref_basis_skew_weight
    } else {
        0.0
    };

    // skew_bps > 0 表示净多头，需要下移买价与卖价以加速出清多头
    let total_shift_bps = -skew_bps + basis_offset_bps;
    let raw_bid_l1 = tob.bid_px * (1.0 + (total_shift_bps - q_cfg.base_edge_offset_bps) / 10_000.0);
    let raw_ask_l1 = tob.ask_px * (1.0 + (total_shift_bps + q_cfg.base_edge_offset_bps) / 10_000.0);

    // 4. 严格 Post-Only (ALO) 贴顶限位：买价 <= ask - 1 tick，卖价 >= bid + 1 tick
    let mut bid_l1 = rules.round_bid_px(raw_bid_l1.min(tob.ask_px - rules.tick_size));
    let mut ask_l1 = rules.round_ask_px(raw_ask_l1.max(tob.bid_px + rules.tick_size));

    // 硬校验自身双边永不交叉
    if bid_l1 >= ask_l1 {
        bid_l1 = rules.round_bid_px(tob.bid_px);
        ask_l1 = rules.round_ask_px(tob.ask_px);
        if bid_l1 >= ask_l1 {
            next_hyst = HysteresisState::default();
            return (
                QuoteDecision {
                    bid_action: SideAction::CancelSide,
                    ask_action: SideAction::CancelSide,
                    reason: "cannot_form_non_crossing_quote",
                },
                next_hyst,
            );
        }
    }

    // 5. 计算合法单档数量（保证名义额严格 >= minNotional）
    let target_notional = q_cfg.level_notional_usd.max(rules.min_notional * 1.08);
    let base_sz_bid = rules.round_size_up(target_notional / bid_l1);
    let base_sz_ask = rules.round_size_up(target_notional / ask_l1);

    let bid_sz = if bid_reduce_only {
        let cap = rules.round_size_down(inv.net_size.abs());
        if cap * bid_l1 < rules.min_notional {
            0.0
        } else {
            base_sz_bid.min(cap)
        }
    } else {
        base_sz_bid
    };

    let ask_sz = if ask_reduce_only {
        let cap = rules.round_size_down(inv.net_size.abs());
        if cap * ask_l1 < rules.min_notional {
            0.0
        } else {
            base_sz_ask.min(cap)
        }
    } else {
        base_sz_ask
    };

    // 6. 按边独立死区检查
    let bid_action = if !allow_bid || bid_sz <= 0.0 {
        next_hyst.last_bid_px = None;
        next_hyst.last_bid_sz = None;
        SideAction::CancelSide
    } else if within_hysteresis(
        hyst.last_bid_px,
        hyst.last_bid_sz,
        bid_l1,
        bid_sz,
        q_cfg.price_hysteresis_bps,
        q_cfg.size_hysteresis_ratio,
    ) {
        SideAction::Keep
    } else {
        next_hyst.last_bid_px = Some(bid_l1);
        next_hyst.last_bid_sz = Some(bid_sz);
        SideAction::Replace(build_levels(
            true,
            bid_l1,
            bid_sz,
            bid_reduce_only,
            q_cfg.levels_per_side,
            q_cfg.level_step_bps,
            rules,
        ))
    };

    let ask_action = if !allow_ask || ask_sz <= 0.0 {
        next_hyst.last_ask_px = None;
        next_hyst.last_ask_sz = None;
        SideAction::CancelSide
    } else if within_hysteresis(
        hyst.last_ask_px,
        hyst.last_ask_sz,
        ask_l1,
        ask_sz,
        q_cfg.price_hysteresis_bps,
        q_cfg.size_hysteresis_ratio,
    ) {
        SideAction::Keep
    } else {
        next_hyst.last_ask_px = Some(ask_l1);
        next_hyst.last_ask_sz = Some(ask_sz);
        SideAction::Replace(build_levels(
            false,
            ask_l1,
            ask_sz,
            ask_reduce_only,
            q_cfg.levels_per_side,
            q_cfg.level_step_bps,
            rules,
        ))
    };

    let reason = if !spread_ok {
        "spread_gate_reduce_only"
    } else if inv_ratio.abs() >= i_cfg.soft_cap_ratio {
        "soft_inventory_cap"
    } else {
        "normal_two_sided"
    };

    (
        QuoteDecision {
            bid_action,
            ask_action,
            reason,
        },
        next_hyst,
    )
}

fn within_hysteresis(
    prev_px: Option<f64>,
    prev_sz: Option<f64>,
    new_px: f64,
    new_sz: f64,
    px_hyst_bps: f64,
    sz_hyst_ratio: f64,
) -> bool {
    let (Some(opx), Some(osz)) = (prev_px, prev_sz) else {
        return false;
    };
    let px_diff_bps = ((new_px - opx).abs() / opx) * 10_000.0;
    let sz_diff_ratio = (new_sz - osz).abs() / osz.max(1e-9);
    px_diff_bps < px_hyst_bps && sz_diff_ratio < sz_hyst_ratio
}

fn build_levels(
    is_buy: bool,
    l1_px: f64,
    sz: f64,
    reduce_only: bool,
    levels: usize,
    step_bps: f64,
    rules: &MarketRules,
) -> Vec<DesiredQuote> {
    let mut out = Vec::with_capacity(levels);
    for i in 0..levels {
        let px = if i == 0 {
            l1_px
        } else if is_buy {
            rules.round_bid_px(l1_px * (1.0 - (i as f64) * step_bps / 10_000.0))
        } else {
            rules.round_ask_px(l1_px * (1.0 + (i as f64) * step_bps / 10_000.0))
        };
        out.push(DesiredQuote {
            is_buy,
            price: px,
            size: sz,
            reduce_only,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cfgs() -> (QuoteConfig, InventoryConfig, MarketRules) {
        (
            QuoteConfig {
                min_spread_bps: 0.40,
                levels_per_side: 1,
                level_notional_usd: 60.0,
                level_step_bps: 0.35,
                base_edge_offset_bps: 0.0,
                price_hysteresis_bps: 0.15,
                size_hysteresis_ratio: 0.15,
                allow_alo_slide: false,
                ref_basis_skew_weight: 0.0,
            },
            InventoryConfig {
                hard_cap_usd: 250.0,
                soft_cap_ratio: 0.70,
                base_skew_bps_at_full: 0.80,
                long_aging_start_secs: 900,
                long_aging_skew_bps_per_min: 0.04,
                long_aging_max_extra_skew_bps: 1.20,
            },
            MarketRules {
                tick_size: 0.001,
                step_size: 0.001,
                min_notional: 50.0,
            },
        )
    }

    #[test]
    fn spread_gate_pauses_new_risk_when_flat() {
        let (q_cfg, i_cfg, rules) = test_cfgs();
        let tob = TopOfBook {
            bid_px: 7350.0,
            bid_sz: 1.0,
            ask_px: 7350.1,
            ask_sz: 1.0,
            mid_px: 7350.05,
            spread_bps: 0.136,
        };
        let (dec, _) = compute_quotes(
            &tob,
            &RefBasisState::default(),
            &InventoryState::default(),
            &rules,
            &HysteresisState::default(),
            &q_cfg,
            &i_cfg,
            0,
        );
        assert!(matches!(dec.bid_action, SideAction::CancelSide));
        assert!(matches!(dec.ask_action, SideAction::CancelSide));
    }

    #[test]
    fn hysteresis_keeps_quotes_within_deadband() {
        let (q_cfg, i_cfg, rules) = test_cfgs();
        let tob = TopOfBook {
            bid_px: 7350.0,
            bid_sz: 1.0,
            ask_px: 7350.5,
            ask_sz: 1.0,
            mid_px: 7350.25,
            spread_bps: 0.68,
        };
        let (d1, h1) = compute_quotes(
            &tob,
            &RefBasisState::default(),
            &InventoryState::default(),
            &rules,
            &HysteresisState::default(),
            &q_cfg,
            &i_cfg,
            0,
        );
        assert!(matches!(d1.bid_action, SideAction::Replace(_)));
        assert!(matches!(d1.ask_action, SideAction::Replace(_)));

        // 0.05 bps 微动小于 0.15 bps 死区 -> 保持不动
        let tob2 = TopOfBook {
            bid_px: 7350.03,
            ask_px: 7350.53,
            mid_px: 7350.28,
            ..tob
        };
        let (d2, _) = compute_quotes(
            &tob2,
            &RefBasisState::default(),
            &InventoryState::default(),
            &rules,
            &h1,
            &q_cfg,
            &i_cfg,
            0,
        );
        assert!(matches!(d2.bid_action, SideAction::Keep));
        assert!(matches!(d2.ask_action, SideAction::Keep));
    }
}
