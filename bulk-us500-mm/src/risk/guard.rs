use crate::config::{InventoryConfig, RiskConfig};
use crate::marketdata::orderbook::{LocalOrderBook, TopOfBook};
use crate::strategy::quote_engine::{InventoryState, RefBasisState};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RiskVerdict {
    Allow,
    /// 仓位超过硬上限：撤掉非减仓/开仓单并进入强制只减仓模式（严格 ALO + reduce_only），
    /// 直到 |inv_ratio| < soft_cap_ratio 后恢复正常报价，或减仓超时升级为 CancelAllHardHalt
    ReduceOnlyFlatten(&'static str),
    /// 立即全撤并进入冷却/重连对账，条件恢复后可解除（仅用于未对账/WS过期/空盘交叉/波动冷却/基差异常）
    CancelAllCooldown(&'static str),
    /// 立即全撤并锁死停机，必须人工介入重启（亏损熔断 / 减仓超时 / 库存数据明显不合理）
    CancelAllHardHalt(&'static str),
}

/// 强制减仓/熔断日志字段快照，确保每次进入与周期打印均包含完整库存观测值
#[derive(Debug, Clone, PartialEq)]
pub struct FlattenLogRecord {
    pub reason: &'static str,
    pub symbol: String,
    pub net_size: f64,
    pub mid: f64,
    pub notional_usd: f64,
    pub hard_cap_usd: f64,
    pub threshold_usd: f64,
    pub elapsed_secs: u64,
    pub account_equity_usd: Option<f64>,
    pub snapshot_margin_notional_usd: Option<f64>,
}

pub struct RiskGuard {
    risk_cfg: RiskConfig,
    inv_cfg: InventoryConfig,
    hard_halted: Option<&'static str>,
    cooldown_until: Option<Instant>,
    flatten_since: Option<Instant>,
    last_flatten_log: Option<Instant>,
    account_reconciled: bool,
}

impl RiskGuard {
    pub fn new(risk_cfg: RiskConfig, inv_cfg: InventoryConfig) -> Self {
        Self {
            risk_cfg,
            inv_cfg,
            hard_halted: None,
            cooldown_until: None,
            flatten_since: None,
            last_flatten_log: None,
            account_reconciled: false,
        }
    }

    pub fn set_account_reconciled(&mut self, ready: bool) {
        self.account_reconciled = ready;
    }

    pub fn hard_cap_threshold_usd(&self) -> f64 {
        self.inv_cfg.hard_cap_usd * self.inv_cfg.hard_cap_buffer_ratio
    }

    pub fn flatten_elapsed_secs(&self, now: Instant) -> u64 {
        self.flatten_since
            .map(|t| now.saturating_duration_since(t).as_secs())
            .unwrap_or(0)
    }

    pub fn should_log_flatten(&self, now: Instant) -> bool {
        match self.last_flatten_log {
            None => true,
            Some(prev) => {
                now.saturating_duration_since(prev)
                    >= Duration::from_secs(self.risk_cfg.flatten_log_interval_secs)
            }
        }
    }

    pub fn mark_flatten_logged(&mut self, now: Instant) {
        self.last_flatten_log = Some(now);
    }

    pub fn build_flatten_log(
        &self,
        reason: &'static str,
        symbol: &str,
        tob: &TopOfBook,
        inv: &InventoryState,
        now: Instant,
    ) -> FlattenLogRecord {
        FlattenLogRecord {
            reason,
            symbol: symbol.to_string(),
            net_size: inv.net_size,
            mid: tob.mid_px,
            notional_usd: (inv.net_size * tob.mid_px).abs(),
            hard_cap_usd: self.inv_cfg.hard_cap_usd,
            threshold_usd: self.hard_cap_threshold_usd(),
            elapsed_secs: self.flatten_elapsed_secs(now),
            account_equity_usd: inv.account_equity_usd,
            snapshot_margin_notional_usd: inv.snapshot_margin_notional_usd,
        }
    }

    /// 校验库存读数是否明显不合理（防解析/单位/快照口径异常导致大额反向平仓）
    fn check_inventory_plausibility(
        &self,
        inv: &InventoryState,
        mid_px: f64,
        notional_usd: f64,
    ) -> Option<&'static str> {
        if !inv.net_size.is_finite() || !mid_px.is_finite() || mid_px <= 0.0 || !notional_usd.is_finite()
        {
            return Some("inventory_implausible_non_finite");
        }

        if let Some(equity) = inv.account_equity_usd {
            if !equity.is_finite()
                || equity <= 0.0
                || notional_usd > equity * self.risk_cfg.max_plausible_notional_to_equity_ratio
            {
                return Some("inventory_implausible_vs_equity");
            }
        }

        // 当库存刚与权威账户快照对齐时，核对仓位名义额与 margin.notional 口径一致性
        if inv.snapshot_synced {
            if let Some(snap_sz) = inv.snapshot_net_size {
                if !snap_sz.is_finite() || (inv.net_size - snap_sz).abs() > 1e-9 {
                    return Some("inventory_mismatch_vs_snapshot_size");
                }
            }
            if let Some(snap_notional) = inv.snapshot_margin_notional_usd {
                if !snap_notional.is_finite() || snap_notional < 0.0 {
                    return Some("inventory_implausible_snapshot_notional");
                }
                // 单标的名义额不应显著超过整个账户的 margin.notional
                if notional_usd > snap_notional * 1.50 + 10.0 {
                    return Some("inventory_exceeds_snapshot_notional");
                }
                // 无其他标的/逐仓仓位时，账户总名义额也不应显著偏离单标的名义额
                if !inv.has_other_positions && snap_notional > notional_usd * 1.50 + 10.0 {
                    return Some("inventory_mismatch_vs_snapshot_notional");
                }
            }
        }

        None
    }

    pub fn evaluate(
        &mut self,
        now: Instant,
        book: &LocalOrderBook,
        inv: &InventoryState,
        ref_basis: &RefBasisState,
        hourly_trading_pnl: f64,
        daily_trading_pnl: f64,
    ) -> RiskVerdict {
        if let Some(reason) = self.hard_halted {
            return RiskVerdict::CancelAllHardHalt(reason);
        }

        // 1. 亏损硬熔断（仅用纯交易 PnL，不拿预估返佣遮盖亏损）
        if hourly_trading_pnl <= -self.risk_cfg.hourly_loss_limit_usd {
            self.hard_halted = Some("hourly_loss_limit_breached");
            return RiskVerdict::CancelAllHardHalt("hourly_loss_limit_breached");
        }
        if daily_trading_pnl <= -self.risk_cfg.daily_loss_limit_usd {
            self.hard_halted = Some("daily_loss_limit_breached");
            return RiskVerdict::CancelAllHardHalt("daily_loss_limit_breached");
        }

        // 2. 账户对账门控（重连后必须完成 l2Snapshot + fullAccount/accountSnapshot）
        if !self.account_reconciled {
            return RiskVerdict::CancelAllCooldown("awaiting_account_reconciliation");
        }

        // 3. BULK WS 本地心跳超时（严禁用 recv - ex）
        let max_stale = Duration::from_millis(self.risk_cfg.ws_stale_timeout_ms);
        if book.is_stale(now, max_stale) {
            return RiskVerdict::CancelAllCooldown("bulk_ws_heartbeat_stale");
        }

        // 4. 订单簿空盘或交叉
        let Some(tob) = book.top_of_book() else {
            return RiskVerdict::CancelAllCooldown("orderbook_empty_or_crossed");
        };

        let notional_usd = (inv.net_size * tob.mid_px).abs();
        let threshold_usd = self.hard_cap_threshold_usd();

        // 5. 库存合理性校验（优先于减仓与冷却，异常数据直接 HardHalt）
        if !inv.net_size.is_finite() || notional_usd > threshold_usd || self.flatten_since.is_some()
        {
            if let Some(bad_reason) =
                self.check_inventory_plausibility(inv, tob.mid_px, notional_usd)
            {
                self.hard_halted = Some(bad_reason);
                return RiskVerdict::CancelAllHardHalt(bad_reason);
            }
        }

        // 6. 短时波动率飙升（如 1s 跳动 > 5 bps）触发冷却（不清除已开始的减仓计时）
        let jump_bps = book.max_jump_bps(
            now,
            Duration::from_millis(self.risk_cfg.vol_jump_window_ms),
        );
        if jump_bps > self.risk_cfg.vol_jump_halt_bps {
            self.cooldown_until =
                Some(now + Duration::from_secs(self.risk_cfg.vol_jump_cooldown_secs));
            return RiskVerdict::CancelAllCooldown("short_term_volatility_jump");
        }

        // 7. 外部慢参考基差异常偏离（60s EMA 残差 > 5 bps）
        if ref_basis.healthy && ref_basis.residual_bps.abs() > self.risk_cfg.ref_basis_dev_halt_bps
        {
            return RiskVerdict::CancelAllCooldown("ref_basis_anomaly_deviation");
        }

        if let Some(until) = self.cooldown_until {
            if now < until {
                return RiskVerdict::CancelAllCooldown("volatility_cooldown_active");
            } else {
                self.cooldown_until = None;
            }
        }

        // 8. 库存硬上限分层状态机：超限进入强制只减仓，回到软上限以下恢复正常，超时升级 HardHalt
        if notional_usd > threshold_usd {
            let started = *self.flatten_since.get_or_insert(now);
            let timeout = Duration::from_secs(self.risk_cfg.flatten_timeout_secs);
            if now.saturating_duration_since(started) >= timeout {
                self.hard_halted = Some("inventory_flatten_timeout");
                return RiskVerdict::CancelAllHardHalt("inventory_flatten_timeout");
            }
            return RiskVerdict::ReduceOnlyFlatten("inventory_hard_cap_exceeded");
        }

        if self.flatten_since.is_some() {
            let inv_ratio = notional_usd / self.inv_cfg.hard_cap_usd;
            if inv_ratio < self.inv_cfg.soft_cap_ratio {
                self.flatten_since = None;
                self.last_flatten_log = None;
                return RiskVerdict::Allow;
            }
            return RiskVerdict::ReduceOnlyFlatten("inventory_hard_cap_flattening");
        }

        RiskVerdict::Allow
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::types::{BookPayload, RawBookLevel};

    fn test_guard() -> RiskGuard {
        let risk_cfg = RiskConfig {
            hourly_loss_limit_usd: 10.0,
            daily_loss_limit_usd: 20.0,
            ws_stale_timeout_ms: 1500,
            vol_jump_window_ms: 1000,
            vol_jump_halt_bps: 5.0,
            vol_jump_cooldown_secs: 15,
            ref_basis_ema_secs: 60.0,
            ref_basis_dev_halt_bps: 5.0,
            flatten_timeout_secs: 120,
            flatten_log_interval_secs: 30,
            max_plausible_notional_to_equity_ratio: 5.0,
            quote_actions_per_sec: 3.0,
            quote_burst: 10.0,
            cancel_reserve_actions_per_sec: 1.0,
            cancel_reserve_burst: 16.0,
        };
        let inv_cfg = InventoryConfig {
            hard_cap_usd: 250.0,
            hard_cap_buffer_ratio: 1.15,
            soft_cap_ratio: 0.70,
            base_skew_bps_at_full: 0.80,
            flatten_extra_skew_bps: 0.30,
            long_aging_start_secs: 900,
            long_aging_skew_bps_per_min: 0.04,
            long_aging_max_extra_skew_bps: 1.20,
        };
        let mut g = RiskGuard::new(risk_cfg, inv_cfg);
        g.set_account_reconciled(true);
        g
    }

    fn book_at(now: Instant, bid: f64, ask: f64) -> LocalOrderBook {
        let mut ob = LocalOrderBook::new();
        ob.apply_snapshot(
            &BookPayload {
                symbol: Some("US500-USD".into()),
                timestamp: 1000,
                levels: [
                    vec![RawBookLevel::Arr(bid, 5.0)],
                    vec![RawBookLevel::Arr(ask, 5.0)],
                ],
            },
            now,
        );
        ob
    }

    #[test]
    fn hard_cap_enters_reduce_only_flatten_and_recovers_below_soft_cap() {
        let t0 = Instant::now();
        let mut g = test_guard();
        let mut ob = book_at(t0, 7350.0, 7350.5);
        let ref_basis = RefBasisState::default();

        // 0.040 * 7350.25 = 294.01 USD > 287.5 USD -> 进入 ReduceOnlyFlatten（而非 CancelAllCooldown）
        let mut inv = InventoryState {
            net_size: 0.040,
            account_equity_usd: Some(400.0),
            snapshot_margin_notional_usd: Some(294.0),
            snapshot_net_size: Some(0.040),
            snapshot_synced: true,
            ..Default::default()
        };
        assert_eq!(
            g.evaluate(t0, &ob, &inv, &ref_basis, 0.0, 0.0),
            RiskVerdict::ReduceOnlyFlatten("inventory_hard_cap_exceeded")
        );

        // 减仓至 ~200 USD（0.80 >= 0.70 软上限）仍保持强制减仓状态
        let t1 = t0 + Duration::from_secs(10);
        ob.mark_ws_heartbeat(t1);
        inv.net_size = 0.0272;
        inv.snapshot_net_size = Some(0.0272);
        inv.snapshot_margin_notional_usd = Some(200.0);
        assert_eq!(
            g.evaluate(t1, &ob, &inv, &ref_basis, 0.0, 0.0),
            RiskVerdict::ReduceOnlyFlatten("inventory_hard_cap_flattening")
        );

        // 回到 ~170 USD（0.68 < 0.70 软上限）恢复正常双边报价
        let t2 = t0 + Duration::from_secs(20);
        ob.mark_ws_heartbeat(t2);
        inv.net_size = 0.0231;
        inv.snapshot_net_size = Some(0.0231);
        inv.snapshot_margin_notional_usd = Some(170.0);
        assert_eq!(
            g.evaluate(t2, &ob, &inv, &ref_basis, 0.0, 0.0),
            RiskVerdict::Allow
        );
    }

    #[test]
    fn flatten_timeout_escalates_to_hard_halt() {
        let t0 = Instant::now();
        let mut g = test_guard();
        let mut ob = book_at(t0, 7350.0, 7350.5);
        let ref_basis = RefBasisState::default();
        let inv = InventoryState {
            net_size: 0.040,
            account_equity_usd: Some(400.0),
            snapshot_margin_notional_usd: Some(294.0),
            snapshot_net_size: Some(0.040),
            snapshot_synced: true,
            ..Default::default()
        };

        assert_eq!(
            g.evaluate(t0, &ob, &inv, &ref_basis, 0.0, 0.0),
            RiskVerdict::ReduceOnlyFlatten("inventory_hard_cap_exceeded")
        );

        let t_mid = t0 + Duration::from_secs(60);
        ob.mark_ws_heartbeat(t_mid);
        assert_eq!(
            g.evaluate(t_mid, &ob, &inv, &ref_basis, 0.0, 0.0),
            RiskVerdict::ReduceOnlyFlatten("inventory_hard_cap_exceeded")
        );

        let t_timeout = t0 + Duration::from_secs(121);
        ob.mark_ws_heartbeat(t_timeout);
        assert_eq!(
            g.evaluate(t_timeout, &ob, &inv, &ref_basis, 0.0, 0.0),
            RiskVerdict::CancelAllHardHalt("inventory_flatten_timeout")
        );
    }

    #[test]
    fn implausible_inventory_triggers_immediate_hard_halt() {
        let t0 = Instant::now();
        let mut g1 = test_guard();
        let ob = book_at(t0, 7350.0, 7350.5);
        let ref_basis = RefBasisState::default();

        // 1. 名义额远超账户权益（权益 400 USD，名义额 7350 USD -> 18.4x > 5.0x）
        let huge_inv = InventoryState {
            net_size: 1.0,
            account_equity_usd: Some(400.0),
            snapshot_margin_notional_usd: Some(7350.0),
            snapshot_net_size: Some(1.0),
            snapshot_synced: true,
            ..Default::default()
        };
        assert_eq!(
            g1.evaluate(t0, &ob, &huge_inv, &ref_basis, 0.0, 0.0),
            RiskVerdict::CancelAllHardHalt("inventory_implausible_vs_equity")
        );

        // 2. 与账户快照 margin.notional 严重矛盾（仓位称 294 USD，快照总名义额称 0 USD）
        let mut g2 = test_guard();
        let mismatch_inv = InventoryState {
            net_size: 0.040,
            account_equity_usd: Some(400.0),
            snapshot_margin_notional_usd: Some(0.0),
            snapshot_net_size: Some(0.040),
            snapshot_synced: true,
            ..Default::default()
        };
        assert_eq!(
            g2.evaluate(t0, &ob, &mismatch_inv, &ref_basis, 0.0, 0.0),
            RiskVerdict::CancelAllHardHalt("inventory_exceeds_snapshot_notional")
        );
    }

    #[test]
    fn preserves_loss_hard_halt_and_volatility_cooldown() {
        let t0 = Instant::now();
        let mut g = test_guard();
        let mut ob = book_at(t0, 7350.0, 7350.5);
        let ref_basis = RefBasisState::default();
        let flat = InventoryState::default();

        // 1s 内价格跳动 > 5 bps -> 进入波动冷却，到期恢复
        ob.apply_snapshot(
            &BookPayload {
                symbol: Some("US500-USD".into()),
                timestamp: 2000,
                levels: [
                    vec![RawBookLevel::Arr(7356.0, 5.0)],
                    vec![RawBookLevel::Arr(7356.5, 5.0)],
                ],
            },
            t0 + Duration::from_millis(200),
        );
        let t_jump = t0 + Duration::from_millis(200);
        assert_eq!(
            g.evaluate(t_jump, &ob, &flat, &ref_basis, 0.0, 0.0),
            RiskVerdict::CancelAllCooldown("short_term_volatility_jump")
        );
        let t_cool = t_jump + Duration::from_secs(5);
        ob.mark_ws_heartbeat(t_cool);
        assert_eq!(
            g.evaluate(t_cool, &ob, &flat, &ref_basis, 0.0, 0.0),
            RiskVerdict::CancelAllCooldown("volatility_cooldown_active")
        );
        let t_after = t_jump + Duration::from_secs(16);
        ob.mark_ws_heartbeat(t_after);
        assert_eq!(
            g.evaluate(t_after, &ob, &flat, &ref_basis, 0.0, 0.0),
            RiskVerdict::Allow
        );

        // 小时亏损 >= 10 USD -> 硬熔断
        assert_eq!(
            g.evaluate(t_after, &ob, &flat, &ref_basis, -10.5, -10.5),
            RiskVerdict::CancelAllHardHalt("hourly_loss_limit_breached")
        );
    }

    #[test]
    fn flatten_log_record_contains_required_fields_and_periodic_interval() {
        let t0 = Instant::now();
        let mut g = test_guard();
        let ob = book_at(t0, 7350.0, 7350.5);
        let tob = ob.top_of_book().unwrap();
        let inv = InventoryState {
            net_size: 0.040,
            account_equity_usd: Some(400.0),
            snapshot_margin_notional_usd: Some(294.0),
            snapshot_net_size: Some(0.040),
            snapshot_synced: true,
            ..Default::default()
        };

        let _ = g.evaluate(t0, &ob, &inv, &RefBasisState::default(), 0.0, 0.0);
        assert!(g.should_log_flatten(t0));
        g.mark_flatten_logged(t0);
        assert!(!g.should_log_flatten(t0 + Duration::from_secs(15)));
        assert!(g.should_log_flatten(t0 + Duration::from_secs(30)));

        let rec = g.build_flatten_log(
            "inventory_hard_cap_exceeded",
            "US500-USD",
            &tob,
            &inv,
            t0 + Duration::from_secs(30),
        );
        assert_eq!(rec.symbol, "US500-USD");
        assert!((rec.net_size - 0.040).abs() < 1e-12);
        assert!((rec.mid - 7350.25).abs() < 1e-9);
        assert!((rec.notional_usd - 294.01).abs() < 1e-6);
        assert!((rec.hard_cap_usd - 250.0).abs() < 1e-9);
        assert!((rec.threshold_usd - 287.5).abs() < 1e-9);
        assert_eq!(rec.elapsed_secs, 30);
    }
}
