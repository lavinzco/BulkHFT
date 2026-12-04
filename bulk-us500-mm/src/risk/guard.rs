use crate::config::{InventoryConfig, RiskConfig};
use crate::marketdata::orderbook::LocalOrderBook;
use crate::strategy::quote_engine::{InventoryState, RefBasisState};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RiskVerdict {
    Allow,
    /// 立即全撤并进入冷却/重连对账，条件恢复后可解除
    CancelAllCooldown(&'static str),
    /// 立即全撤并锁死停机，必须人工介入重启
    CancelAllHardHalt(&'static str),
}

pub struct RiskGuard {
    risk_cfg: RiskConfig,
    inv_cfg: InventoryConfig,
    hard_halted: Option<&'static str>,
    cooldown_until: Option<Instant>,
    account_reconciled: bool,
}

impl RiskGuard {
    pub fn new(risk_cfg: RiskConfig, inv_cfg: InventoryConfig) -> Self {
        Self {
            risk_cfg,
            inv_cfg,
            hard_halted: None,
            cooldown_until: None,
            account_reconciled: false,
        }
    }

    pub fn set_account_reconciled(&mut self, ready: bool) {
        self.account_reconciled = ready;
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

        // 5. 库存超硬上限保护（防止成交回执竞态导致失控）
        if (inv.net_size * tob.mid_px).abs() > self.inv_cfg.hard_cap_usd * 1.15 {
            return RiskVerdict::CancelAllCooldown("inventory_hard_cap_exceeded");
        }

        // 6. 短时波动率飙升（如 1s 跳动 > 5 bps）触发冷却
        let jump_bps = book.max_jump_bps(
            now,
            Duration::from_millis(self.risk_cfg.vol_jump_window_ms),
        );
        if jump_bps > self.risk_cfg.vol_jump_halt_bps {
            self.cooldown_until = Some(now + Duration::from_secs(self.risk_cfg.vol_jump_cooldown_secs));
            return RiskVerdict::CancelAllCooldown("short_term_volatility_jump");
        }

        // 7. 外部慢参考基差异常偏离（60s EMA 残差 > 5 bps）
        if ref_basis.healthy && ref_basis.residual_bps.abs() > self.risk_cfg.ref_basis_dev_halt_bps {
            return RiskVerdict::CancelAllCooldown("ref_basis_anomaly_deviation");
        }

        if let Some(until) = self.cooldown_until {
            if now < until {
                return RiskVerdict::CancelAllCooldown("volatility_cooldown_active");
            } else {
                self.cooldown_until = None;
            }
        }

        RiskVerdict::Allow
    }
}
