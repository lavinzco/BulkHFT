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
    /// 最近一次权威账户快照的账户总权益（margin.total_margin），用于合理性校验
    pub account_equity_usd: Option<f64>,
    /// 最近一次权威账户快照上报的账户总名义额（margin.notional），用于交叉核对
    pub snapshot_margin_notional_usd: Option<f64>,
    /// 最近一次权威账户快照中的本标的净仓
    pub snapshot_net_size: Option<f64>,
    /// 账户快照中是否存在其他标的或逐仓仓位
    pub has_other_positions: bool,
    /// 当前 net_size 是否刚与权威账户快照对齐（中间未叠加未对账的增量 fill）
    pub snapshot_synced: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuoteMode {
    /// 正常模式：受点差门控与 70% 软上限约束
    Normal,
    /// 硬上限强制只减仓模式：忽略加仓侧与窄点差门控，仅允许 reduce_only 减仓侧，
    /// 报价更主动但严格 ALO / post-only（永不跨盘吃单）
    ForceReduceOnly,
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
    mode: QuoteMode,
    now_ns: u64,
) -> (QuoteDecision, HysteresisState) {
    let mut next_hyst = hyst.clone();
    let net_notional = inv.net_size * tob.mid_px;
    let inv_ratio = (net_notional / i_cfg.hard_cap_usd).clamp(-1.5, 1.5);
    let force_flatten = mode == QuoteMode::ForceReduceOnly;

    // 1. 决定允许挂单的方向与 reduce_only 标记
    let spread_ok = tob.spread_bps >= q_cfg.min_spread_bps;
    let mut allow_bid;
    let mut allow_ask;
    let mut bid_reduce_only = false;
    let mut ask_reduce_only = false;

    if force_flatten {
        // 硬上限强制减仓：严禁加仓侧，忽略窄点差门控，只挂能减小 |net_size| 的一侧
        if inv.net_size > 1e-12 {
            allow_bid = false;
            allow_ask = true;
            ask_reduce_only = true;
        } else if inv.net_size < -1e-12 {
            allow_bid = true;
            bid_reduce_only = true;
            allow_ask = false;
        } else {
            allow_bid = false;
            allow_ask = false;
        }
    } else {
        allow_bid = spread_ok;
        allow_ask = spread_ok;

        if !spread_ok {
            if inv.net_size < -1e-12 {
                allow_bid = true;
                bid_reduce_only = true;
            } else if inv.net_size > 1e-12 {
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
    }

    // 3. 库存偏斜 + 多头持仓老化衰减（防 +0.125 bps/h 资金费侵蚀）+ 硬上限减仓主动偏斜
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
    if force_flatten {
        if inv.net_size > 1e-12 {
            skew_bps += i_cfg.flatten_extra_skew_bps.max(0.0);
        } else if inv.net_size < -1e-12 {
            skew_bps -= i_cfg.flatten_extra_skew_bps.max(0.0);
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
    let bid_edge_bps = if force_flatten && bid_reduce_only {
        0.0
    } else {
        q_cfg.base_edge_offset_bps
    };
    let ask_edge_bps = if force_flatten && ask_reduce_only {
        0.0
    } else {
        q_cfg.base_edge_offset_bps
    };

    let raw_bid_l1 = tob.bid_px * (1.0 + (total_shift_bps - bid_edge_bps) / 10_000.0);
    let raw_ask_l1 = tob.ask_px * (1.0 + (total_shift_bps + ask_edge_bps) / 10_000.0);

    // 4. 严格 Post-Only (ALO) 限位 + 常规模式防自我抬价螺旋钳位：
    // - 常规模式（非 ForceReduceOnly 且 !allow_improve_bbo_in_normal）：
    //   买单硬钳位 <= 外部真买一（tob.bid_px），卖单硬钳位 >= 外部真卖一（tob.ask_px），
    //   绝不允许 +skew 叠加在顶档上自我爬坡或被 8ms 抢跑机器人牵引压死点差。
    // - 强制减仓模式（ForceReduceOnly）：允许贴近对手盘 1 tick 以加速卸仓（仍严格 ALO）。
    let bid_upper_bound = if !force_flatten && !q_cfg.allow_improve_bbo_in_normal {
        tob.bid_px.min(tob.ask_px - rules.tick_size)
    } else {
        tob.ask_px - rules.tick_size
    };
    let ask_lower_bound = if !force_flatten && !q_cfg.allow_improve_bbo_in_normal {
        tob.ask_px.max(tob.bid_px + rules.tick_size)
    } else {
        tob.bid_px + rules.tick_size
    };

    let mut bid_l1 = rules.round_bid_px(raw_bid_l1.min(bid_upper_bound));
    if bid_l1 >= tob.ask_px - 1e-12 {
        bid_l1 = rules.round_bid_px(tob.ask_px - rules.tick_size);
    }
    let mut ask_l1 = rules.round_ask_px(raw_ask_l1.max(ask_lower_bound));
    if ask_l1 <= tob.bid_px + 1e-12 {
        ask_l1 = rules.round_ask_px(tob.bid_px + rules.tick_size);
    }

    // 仅在双边同时报价时检查自身双边交叉；单边减仓已由严格贴顶限位保证不撞盘
    if allow_bid && allow_ask && bid_l1 >= ask_l1 {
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

    // 5. 计算合法单档数量（保证名义额严格 >= minNotional，且减仓数量永不超过 |net_size|）
    let target_notional = q_cfg.level_notional_usd.max(rules.min_notional * 1.08);
    let base_sz_bid = rules.round_size_up(target_notional / bid_l1);
    let base_sz_ask = rules.round_size_up(target_notional / ask_l1);

    let mut reduce_below_min_notional = false;

    let bid_sz = if bid_reduce_only {
        let cap = rules.round_size_down(inv.net_size.abs());
        if cap <= 0.0 || cap * bid_l1 < rules.min_notional {
            reduce_below_min_notional = allow_bid;
            0.0
        } else {
            let sz = base_sz_bid.min(cap);
            if sz * bid_l1 < rules.min_notional {
                reduce_below_min_notional = allow_bid;
                0.0
            } else {
                sz
            }
        }
    } else {
        base_sz_bid
    };

    let ask_sz = if ask_reduce_only {
        let cap = rules.round_size_down(inv.net_size.abs());
        if cap <= 0.0 || cap * ask_l1 < rules.min_notional {
            reduce_below_min_notional = allow_ask;
            0.0
        } else {
            let sz = base_sz_ask.min(cap);
            if sz * ask_l1 < rules.min_notional {
                reduce_below_min_notional = allow_ask;
                0.0
            } else {
                sz
            }
        }
    } else {
        base_sz_ask
    };

    // reduce_only 单侧集中在 1 档，确保总挂单减仓量严格 <= |net_size| 且不把尺寸拆碎低于 minNotional
    let bid_levels = if bid_reduce_only {
        1
    } else {
        q_cfg.levels_per_side
    };
    let ask_levels = if ask_reduce_only {
        1
    } else {
        q_cfg.levels_per_side
    };

    // 6. 按边独立死区检查
    let bid_action = if !allow_bid || bid_sz <= 0.0 || bid_l1 >= tob.ask_px - 1e-12 {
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
            bid_levels,
            q_cfg.level_step_bps,
            rules,
        ))
    };

    let ask_action = if !allow_ask || ask_sz <= 0.0 || ask_l1 <= tob.bid_px + 1e-12 {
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
            ask_levels,
            q_cfg.level_step_bps,
            rules,
        ))
    };

    let reason = if force_flatten {
        if reduce_below_min_notional {
            "hard_cap_flatten_below_min_notional"
        } else {
            "hard_cap_force_reduce_only"
        }
    } else if !spread_ok {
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
                levels_per_side: 2,
                level_notional_usd: 60.0,
                level_step_bps: 0.35,
                base_edge_offset_bps: 0.0,
                price_hysteresis_bps: 0.15,
                size_hysteresis_ratio: 0.15,
                allow_alo_slide: false,
                allow_improve_bbo_in_normal: false,
                ref_basis_skew_weight: 0.0,
            },
            InventoryConfig {
                hard_cap_usd: 250.0,
                hard_cap_buffer_ratio: 1.15,
                soft_cap_ratio: 0.70,
                base_skew_bps_at_full: 0.80,
                flatten_extra_skew_bps: 0.30,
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
            QuoteMode::Normal,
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
            QuoteMode::Normal,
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
            QuoteMode::Normal,
            0,
        );
        assert!(matches!(d2.bid_action, SideAction::Keep));
        assert!(matches!(d2.ask_action, SideAction::Keep));
    }

    #[test]
    fn force_reduce_only_long_emits_only_post_only_reduce_ask() {
        let (q_cfg, i_cfg, rules) = test_cfgs();
        // 即使点差极窄（< 0.40 bps），强制减仓仍须挂出严格 post-only 减仓卖单
        let tob = TopOfBook {
            bid_px: 7350.0,
            bid_sz: 1.0,
            ask_px: 7350.10,
            ask_sz: 1.0,
            mid_px: 7350.05,
            spread_bps: 0.136,
        };
        let inv = InventoryState {
            net_size: 0.040, // ~294 USD (> 287.5 USD)
            avg_entry_px: 7350.0,
            ..Default::default()
        };

        let (dec, _) = compute_quotes(
            &tob,
            &RefBasisState::default(),
            &inv,
            &rules,
            &HysteresisState::default(),
            &q_cfg,
            &i_cfg,
            QuoteMode::ForceReduceOnly,
            0,
        );
        assert_eq!(dec.reason, "hard_cap_force_reduce_only");
        assert!(matches!(dec.bid_action, SideAction::CancelSide));
        match dec.ask_action {
            SideAction::Replace(qs) => {
                assert_eq!(qs.len(), 1);
                let q = qs[0];
                assert!(!q.is_buy);
                assert!(q.reduce_only);
                assert!(q.price > tob.bid_px, "must remain strictly post-only (ALO)");
                assert!(q.size <= inv.net_size.abs());
                assert!(q.size * q.price >= rules.min_notional);
            }
            other => panic!("expected Replace on ask side, got {:?}", other),
        }
    }

    #[test]
    fn force_reduce_only_short_caps_size_to_position_and_stays_post_only() {
        let (q_cfg, i_cfg, rules) = test_cfgs();
        let tob = TopOfBook {
            bid_px: 7350.0,
            bid_sz: 1.0,
            ask_px: 7350.60,
            ask_sz: 1.0,
            mid_px: 7350.30,
            spread_bps: 0.816,
        };
        // 仓位 0.0075 (~55.1 USD)：>= minNotional(50)，但小于单档目标 60 USD -> 不得超过 |net_size|
        let inv = InventoryState {
            net_size: -0.0075,
            avg_entry_px: 7350.0,
            ..Default::default()
        };

        let (dec, _) = compute_quotes(
            &tob,
            &RefBasisState::default(),
            &inv,
            &rules,
            &HysteresisState::default(),
            &q_cfg,
            &i_cfg,
            QuoteMode::ForceReduceOnly,
            0,
        );
        assert!(matches!(dec.ask_action, SideAction::CancelSide));
        match dec.bid_action {
            SideAction::Replace(qs) => {
                assert_eq!(qs.len(), 1);
                let q = qs[0];
                assert!(q.is_buy);
                assert!(q.reduce_only);
                assert!(q.price < tob.ask_px, "must remain strictly post-only (ALO)");
                assert!(q.size <= inv.net_size.abs() + 1e-12);
                assert!(q.size * q.price >= rules.min_notional);
            }
            other => panic!("expected Replace on bid side, got {:?}", other),
        }
    }

    #[test]
    fn force_reduce_only_cancels_instead_of_emitting_below_min_notional() {
        let (q_cfg, i_cfg, rules) = test_cfgs();
        let tob = TopOfBook {
            bid_px: 7350.0,
            bid_sz: 1.0,
            ask_px: 7350.60,
            ask_sz: 1.0,
            mid_px: 7350.30,
            spread_bps: 0.816,
        };
        // 剩余仓位约 29.4 USD < minNotional (50 USD) -> 不得生成违规小单，直接撤单
        let inv = InventoryState {
            net_size: 0.004,
            avg_entry_px: 7350.0,
            ..Default::default()
        };

        let (dec, _) = compute_quotes(
            &tob,
            &RefBasisState::default(),
            &inv,
            &rules,
            &HysteresisState::default(),
            &q_cfg,
            &i_cfg,
            QuoteMode::ForceReduceOnly,
            0,
        );
        assert_eq!(dec.reason, "hard_cap_flatten_below_min_notional");
        assert!(matches!(dec.bid_action, SideAction::CancelSide));
        assert!(matches!(dec.ask_action, SideAction::CancelSide));
    }

    #[test]
    fn normal_mode_restores_two_sided_quotes_below_soft_cap() {
        let (q_cfg, i_cfg, rules) = test_cfgs();
        let tob = TopOfBook {
            bid_px: 7350.0,
            bid_sz: 1.0,
            ask_px: 7350.50,
            ask_sz: 1.0,
            mid_px: 7350.25,
            spread_bps: 0.68,
        };
        // ~147 USD -> inv_ratio ~0.59 < 0.70 -> 恢复双边正常报价
        let inv = InventoryState {
            net_size: 0.020,
            avg_entry_px: 7350.0,
            ..Default::default()
        };

        let (dec, _) = compute_quotes(
            &tob,
            &RefBasisState::default(),
            &inv,
            &rules,
            &HysteresisState::default(),
            &q_cfg,
            &i_cfg,
            QuoteMode::Normal,
            0,
        );
        assert_eq!(dec.reason, "normal_two_sided");
        assert!(matches!(dec.bid_action, SideAction::Replace(_)));
        assert!(matches!(dec.ask_action, SideAction::Replace(_)));
    }

    #[test]
    fn normal_mode_never_steps_inside_external_bbo_preventing_ladder_spiral() {
        let (q_cfg, i_cfg, rules) = test_cfgs();
        // 复现 2026-12-07 12:53:44 现场：盘口 [7265.961, 7266.859] (1.236 bps)，持空仓 -$50 (q = -0.20 -> +0.16 bps skew)
        let tob1 = TopOfBook {
            bid_px: 7265.961,
            bid_sz: 0.0749,
            ask_px: 7266.859,
            ask_sz: 0.2558,
            mid_px: 7266.410,
            spread_bps: 1.236,
        };
        let short_inv = InventoryState {
            net_size: -50.0 / 7266.410,
            avg_entry_px: 7266.410,
            ..Default::default()
        };

        let (d1, h1) = compute_quotes(
            &tob1,
            &RefBasisState::default(),
            &short_inv,
            &rules,
            &HysteresisState::default(),
            &q_cfg,
            &i_cfg,
            QuoteMode::Normal,
            0,
        );

        // 买单（减仓侧）硬钳位在外部真买一 7265.961，绝不跳到 7266.077 触发螺旋；
        // 卖单（加仓侧）按库存偏斜上移外退 > 7266.859
        match d1.bid_action {
            SideAction::Replace(qs) => {
                assert!((qs[0].price - 7265.961).abs() < 1e-9);
            }
            other => panic!("expected Replace on bid, got {:?}", other),
        }
        match d1.ask_action {
            SideAction::Replace(qs) => {
                assert!(qs[0].price > tob1.ask_px, "increasing side should retreat above ask BBO");
            }
            other => panic!("expected Replace on ask, got {:?}", other),
        }

        // 即使 8ms 抢跑机器人顶高 1 tick 到 7265.962，死区校验保持 Keep，彻底杜绝追价内卷
        let tob2 = TopOfBook {
            bid_px: 7265.962,
            ..tob1
        };
        let (d2, _) = compute_quotes(
            &tob2,
            &RefBasisState::default(),
            &short_inv,
            &rules,
            &h1,
            &q_cfg,
            &i_cfg,
            QuoteMode::Normal,
            0,
        );
        assert!(matches!(d2.bid_action, SideAction::Keep));
    }
}
