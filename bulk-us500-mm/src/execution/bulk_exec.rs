use crate::config::{ExchangeConfig, RiskConfig};
use crate::execution::signer::BulkSigner;
use crate::protocol::types::{
    FullAccountData, FullAccountEnvelope, MarketRules, OrderActionStatus, OrderResponse, SignedQty,
};
use crate::strategy::quote_engine::DesiredQuote;
use anyhow::{Context, Result};
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct LiveOrder {
    pub oid: String,
    pub is_buy: bool,
    pub price: f64,
    pub remaining_abs_sz: f64,
}

pub struct TokenBucket {
    rate: f64,
    burst: f64,
    tokens: f64,
    last: Instant,
}

impl TokenBucket {
    pub fn new(rate: f64, burst: f64) -> Self {
        Self {
            rate,
            burst,
            tokens: burst,
            last: Instant::now(),
        }
    }

    pub fn try_acquire(&mut self, cost: f64) -> bool {
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.rate).min(self.burst);
        self.last = now;
        if self.tokens >= cost {
            self.tokens -= cost;
            true
        } else {
            false
        }
    }
}

/// 生成不包含密钥/签名的回执摘要（限长 512 字节）用于 warn 日志排查
pub fn summarize_response_redacted(raw: &Value) -> String {
    let mut sanitized = raw.clone();
    if let Some(map) = sanitized.as_object_mut() {
        for key in ["signature", "signer", "secret", "privateKey"] {
            if map.contains_key(key) {
                map.insert(key.to_string(), Value::String("<REDACTED>".to_string()));
            }
        }
    }
    let s = sanitized.to_string();
    const MAX_LEN: usize = 512;
    if s.len() <= MAX_LEN {
        s
    } else {
        let mut end = MAX_LEN;
        while !s.is_char_boundary(end) && end > 0 {
            end -= 1;
        }
        format!("{}...(truncated)", &s[..end])
    }
}

pub struct BulkExecutor {
    http: Client,
    rest_base: String,
    symbol: String,
    signer: Arc<BulkSigner>,
    quote_bucket: TokenBucket,
    cancel_bucket: TokenBucket,
    pub live_orders: HashMap<String, LiveOrder>,
    /// 挂单状态是否未与交易所同步（为 true 时禁止发送新的普通报价，仅允许 cancel_all 与 REST 对账）
    orders_unsynced: bool,
    unsynced_reason: Option<&'static str>,
    /// 最近一次从 REST fullAccount 或 WS accountSnapshot 观测到的交易所本标的活单数
    observed_exchange_open_orders: usize,
    /// 开仓挂单数硬上限（默认 2 * levels_per_side + 2）
    max_open_orders: usize,
}

impl BulkExecutor {
    pub fn new(
        ex_cfg: &ExchangeConfig,
        risk_cfg: &RiskConfig,
        max_open_orders: usize,
        signer: Arc<BulkSigner>,
    ) -> Result<Self> {
        let http = Client::builder()
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_nodelay(true)
            .timeout(Duration::from_secs(5))
            .build()?;

        Ok(Self {
            http,
            rest_base: ex_cfg.rest_base_url.trim_end_matches('/').to_string(),
            symbol: ex_cfg.symbol.clone(),
            signer,
            quote_bucket: TokenBucket::new(risk_cfg.quote_actions_per_sec, risk_cfg.quote_burst),
            cancel_bucket: TokenBucket::new(
                risk_cfg.cancel_reserve_actions_per_sec,
                risk_cfg.cancel_reserve_burst,
            ),
            live_orders: HashMap::new(),
            orders_unsynced: false,
            unsynced_reason: None,
            observed_exchange_open_orders: 0,
            max_open_orders,
        })
    }

    pub fn is_orders_unsynced(&self) -> bool {
        self.orders_unsynced
    }

    pub fn unsynced_reason(&self) -> Option<&'static str> {
        self.unsynced_reason
    }

    pub fn mark_orders_unsynced(&mut self, reason: &'static str) {
        self.orders_unsynced = true;
        self.unsynced_reason = Some(reason);
    }

    pub fn max_open_orders(&self) -> usize {
        self.max_open_orders
    }

    pub fn observed_exchange_open_orders(&self) -> usize {
        self.observed_exchange_open_orders
    }

    /// 挂单统计口径：取本地 live_orders 与最近一次观测到的 REST/WS 交易所挂单数中的较大值
    pub fn effective_open_orders(&self) -> usize {
        self.live_orders.len().max(self.observed_exchange_open_orders)
    }

    pub fn is_open_order_cap_exceeded(&self) -> bool {
        self.effective_open_orders() > self.max_open_orders
    }

    /// 未同步或挂单超限时严格禁止新挂单
    pub fn can_submit_new_quotes(&self) -> bool {
        !self.orders_unsynced && !self.is_open_order_cap_exceeded()
    }

    /// 启动时动态获取 /exchangeInfo 合约精度，禁止写死 tickSize / stepSize / minNotional
    pub async fn fetch_market_rules(&self) -> Result<(MarketRules, Value)> {
        let url = format!("{}/exchangeInfo", self.rest_base);
        let raw: Value = self.http.get(&url).send().await?.json().await?;

        let list = raw
            .as_array()
            .or_else(|| raw.get("markets").and_then(Value::as_array))
            .or_else(|| raw.get("symbols").and_then(Value::as_array))
            .context("unexpected /exchangeInfo structure")?;

        let entry = list
            .iter()
            .find(|m| {
                m.get("symbol")
                    .and_then(Value::as_str)
                    .map(|s| s == self.symbol)
                    .unwrap_or(false)
            })
            .with_context(|| format!("symbol {} not found in /exchangeInfo", self.symbol))?;

        let tick_size = entry
            .get("tickSize")
            .and_then(Value::as_f64)
            .context("missing tickSize")?;
        let step_size = entry
            .get("lotSize")
            .or_else(|| entry.get("stepSize"))
            .or_else(|| entry.get("sizeIncrement"))
            .and_then(Value::as_f64)
            .context("missing lotSize/stepSize/sizeIncrement")?;
        let min_notional = entry
            .get("minNotional")
            .and_then(Value::as_f64)
            .unwrap_or(50.0);

        Ok((
            MarketRules {
                tick_size,
                step_size,
                min_notional,
            },
            entry.clone(),
        ))
    }

    /// 无签名全量账户对账：POST /api/v1/account (type: "fullAccount")
    pub async fn fetch_full_account(&self) -> Result<(FullAccountData, Value)> {
        let url = format!("{}/account", self.rest_base);
        let body = json!({
            "type": "fullAccount",
            "user": self.signer.account_pubkey(),
        });
        let raw: Value = self.http.post(&url).json(&body).send().await?.json().await?;
        let envelopes: Vec<FullAccountEnvelope> = serde_json::from_value(raw.clone())
            .with_context(|| format!("failed to parse fullAccount array: {}", raw))?;
        let first = envelopes
            .into_iter()
            .next()
            .context("empty fullAccount response array")?;
        Ok((first.full_account, raw))
    }

    /// 权威重建本地活单缓存（统一将 openOrders[].orderId 映射为内部 oid 键）。
    /// 重要约束：仅允许由 REST `fetch_full_account()` 调用，严禁由 WS `accountSnapshot` 调用！
    pub fn reconcile_open_orders(&mut self, account: &FullAccountData) {
        self.live_orders.clear();
        for o in &account.open_orders {
            if o.symbol == self.symbol {
                self.live_orders.insert(
                    o.order_id.clone(),
                    LiveOrder {
                        oid: o.order_id.clone(),
                        is_buy: !o.size.is_sell(),
                        price: o.price,
                        remaining_abs_sz: o.size.abs(),
                    },
                );
            }
        }
        self.observed_exchange_open_orders = self.live_orders.len();
        if self.live_orders.len() > self.max_open_orders {
            self.mark_orders_unsynced("open_orders_cap_exceeded_after_reconcile");
        } else {
            self.orders_unsynced = false;
            self.unsynced_reason = None;
        }
    }

    /// 仅观测 WS `accountSnapshot` 中的 openOrders（绝不 `clear()` 本地 `live_orders`）。
    /// 若 WS 快照空/少于本地、多于本地、ID 不一致或超挂单上限，则标记 `orders_unsynced` 阻止新挂并等待 REST 对账。
    pub fn observe_ws_open_orders(&mut self, account: &FullAccountData) -> usize {
        let ws_orders: Vec<&crate::protocol::types::AccountOpenOrder> = account
            .open_orders
            .iter()
            .filter(|o| o.symbol == self.symbol)
            .collect();
        let ws_count = ws_orders.len();
        self.observed_exchange_open_orders = ws_count;

        if ws_count > self.max_open_orders {
            self.mark_orders_unsynced("ws_open_orders_cap_exceeded");
            tracing::warn!(
                local_live_orders = self.live_orders.len(),
                exchange_open_orders = ws_count,
                cap = self.max_open_orders,
                "WS accountSnapshot openOrders exceeded cap; marking orders_unsynced"
            );
        } else if !self.live_orders.is_empty() && ws_count < self.live_orders.len() {
            // 严禁 clear() 本地活单，改为标记 unsynced 并暂停新挂，交由 REST fullAccount 对账
            self.mark_orders_unsynced("ws_snapshot_fewer_open_orders");
            tracing::warn!(
                local_live_orders = self.live_orders.len(),
                exchange_open_orders = ws_count,
                cap = self.max_open_orders,
                "WS accountSnapshot reported fewer/empty openOrders than local live_orders; preserving local cache and marking orders_unsynced"
            );
        } else if ws_count > self.live_orders.len() {
            self.mark_orders_unsynced("ws_snapshot_more_open_orders");
            tracing::warn!(
                local_live_orders = self.live_orders.len(),
                exchange_open_orders = ws_count,
                cap = self.max_open_orders,
                "WS accountSnapshot reported more openOrders than local live_orders; marking orders_unsynced"
            );
        } else if !self.live_orders.is_empty()
            && ws_orders
                .iter()
                .any(|o| !self.live_orders.contains_key(&o.order_id))
        {
            self.mark_orders_unsynced("ws_snapshot_open_order_id_mismatch");
            tracing::warn!(
                local_live_orders = self.live_orders.len(),
                exchange_open_orders = ws_count,
                "WS accountSnapshot openOrders IDs differ from local live_orders; marking orders_unsynced"
            );
        }

        ws_count
    }

    /// 解析并应用批量下撤单回执。
    /// 若已发送 new_quotes 但回执非预期/缺少 Working oid，则标记 orders_unsynced 并记录不含密钥的摘要。
    pub fn apply_batch_order_response(
        &mut self,
        cancel_oids: &[String],
        new_quotes: &[DesiredQuote],
        resp: &OrderResponse,
        raw: &Value,
    ) {
        let summary = summarize_response_redacted(raw);

        // 鉴权/协议级错误在 HTTP 200 时也会通过 status == "error" 返回
        if resp.status != "ok" {
            self.mark_orders_unsynced("order_response_status_not_ok");
            tracing::warn!(
                status = %resp.status,
                summary = %summary,
                "POST /order returned status != ok; marking orders_unsynced"
            );
            return;
        }

        let Some(body) = &resp.response else {
            if !new_quotes.is_empty() || !cancel_oids.is_empty() {
                self.mark_orders_unsynced("order_response_missing_body");
                tracing::warn!(
                    summary = %summary,
                    "POST /order status=ok but missing response body; marking orders_unsynced"
                );
            }
            return;
        };

        let expected = cancel_oids.len() + new_quotes.len();
        if body.data.statuses.len() < expected {
            self.mark_orders_unsynced("order_response_statuses_short");
            tracing::warn!(
                expected,
                actual = body.data.statuses.len(),
                summary = %summary,
                "POST /order statuses count shorter than submitted actions; marking orders_unsynced"
            );
            return;
        }

        // 1. 处理撤单回执
        for (oid, st_val) in cancel_oids.iter().zip(body.data.statuses.iter()) {
            match OrderActionStatus::parse_value(st_val) {
                OrderActionStatus::Error { message } => {
                    self.mark_orders_unsynced("cancel_action_error");
                    tracing::warn!(
                        %oid,
                        %message,
                        summary = %summary,
                        "cancel action returned error; keeping oid and marking orders_unsynced"
                    );
                }
                _ => {
                    self.live_orders.remove(oid);
                }
            }
        }

        // 2. 处理新报价回执：必须解析到带非空 oid 的仍在场上状态
        //    （resting / working / modified / triggered）。缺 oid 或未知标签仍标记 unsynced。
        let mut live_parsed = 0usize;
        let mut known_non_resting = 0usize;
        let mut unexpected_or_missing_oid = false;

        for (q, st_val) in new_quotes
            .iter()
            .zip(body.data.statuses[cancel_oids.len()..expected].iter())
        {
            match OrderActionStatus::parse_value(st_val) {
                OrderActionStatus::Resting { oid, remaining_sz } => {
                    self.note_accepted_open_order(
                        q,
                        oid,
                        remaining_sz,
                        &mut live_parsed,
                        &mut unexpected_or_missing_oid,
                    );
                }
                OrderActionStatus::Working {
                    oid,
                    remaining_sz,
                    ..
                } => {
                    self.note_accepted_open_order(
                        q,
                        oid,
                        Some(remaining_sz),
                        &mut live_parsed,
                        &mut unexpected_or_missing_oid,
                    );
                }
                OrderActionStatus::Modified { oid, new_sz } => {
                    self.note_accepted_open_order(
                        q,
                        oid,
                        new_sz,
                        &mut live_parsed,
                        &mut unexpected_or_missing_oid,
                    );
                }
                OrderActionStatus::Triggered { oid } => {
                    self.note_accepted_open_order(
                        q,
                        oid,
                        None,
                        &mut live_parsed,
                        &mut unexpected_or_missing_oid,
                    );
                }
                OrderActionStatus::RejectedCrossing { oid } => {
                    known_non_resting += 1;
                    tracing::debug!(%oid, "ALO rejectedCrossing");
                }
                OrderActionStatus::RejectedDuplicate { oid } => {
                    known_non_resting += 1;
                    tracing::warn!(%oid, "order rejectedDuplicate");
                }
                OrderActionStatus::RejectedRiskLimit { oid, reason }
                | OrderActionStatus::RejectedInvalid { oid, reason } => {
                    known_non_resting += 1;
                    tracing::warn!(%oid, ?reason, "order rejected by exchange");
                }
                OrderActionStatus::Filled { oid, .. } => {
                    known_non_resting += 1;
                    tracing::debug!(%oid, "order filled immediately");
                }
                OrderActionStatus::PartiallyFilled { .. } => {
                    unexpected_or_missing_oid = true;
                }
                OrderActionStatus::Error { message } => {
                    unexpected_or_missing_oid = true;
                    tracing::warn!(%message, summary = %summary, "action-level error in OrderResponse");
                }
                OrderActionStatus::Other { tag, .. } => {
                    unexpected_or_missing_oid = true;
                    tracing::warn!(%tag, summary = %summary, "unexpected status tag in OrderResponse");
                }
            }
        }

        if !new_quotes.is_empty()
            && (unexpected_or_missing_oid || live_parsed + known_non_resting != new_quotes.len())
        {
            self.mark_orders_unsynced("order_response_missing_working_oid");
            tracing::warn!(
                submitted_quotes = new_quotes.len(),
                live_parsed,
                known_non_resting,
                summary = %summary,
                "POST /order did not parse expected live oids (resting/working/modified/triggered) for submitted quotes; marking orders_unsynced"
            );
        }

        if self.live_orders.len() > self.observed_exchange_open_orders {
            self.observed_exchange_open_orders = self.live_orders.len();
        }
    }

    /// 常规批量改单（消耗 quote_bucket；未同步/超上限时拒绝发新单，绝不挤占撤单桶）
    pub async fn execute_batch_quote(
        &mut self,
        cancel_oids: Vec<String>,
        new_quotes: Vec<DesiredQuote>,
        allow_alo_slide: bool,
    ) -> Result<Option<(OrderResponse, Value, f64)>> {
        if !new_quotes.is_empty() && !self.can_submit_new_quotes() {
            tracing::warn!(
                orders_unsynced = self.orders_unsynced,
                unsynced_reason = ?self.unsynced_reason,
                local_live_orders = self.live_orders.len(),
                exchange_open_orders = self.observed_exchange_open_orders,
                cap = self.max_open_orders,
                "refusing to submit new_quotes while orders_unsynced or open-order cap exceeded"
            );
            return Ok(None);
        }

        let projected_open = self.live_orders.len().saturating_sub(cancel_oids.len()) + new_quotes.len();
        if !new_quotes.is_empty() && projected_open > self.max_open_orders {
            self.mark_orders_unsynced("projected_open_orders_exceed_cap");
            tracing::warn!(
                projected_open,
                local_live_orders = self.live_orders.len(),
                cap = self.max_open_orders,
                "refusing to submit new_quotes because projected open orders exceed cap"
            );
            return Ok(None);
        }

        let action_cost = (cancel_oids.len() + new_quotes.len()) as f64;
        if action_cost == 0.0 {
            return Ok(None);
        }
        if !self.quote_bucket.try_acquire(action_cost) {
            tracing::warn!(cost = action_cost, "quote token bucket throttled, skipping cycle");
            return Ok(None);
        }

        let payload = self.signer.sign_batch_cancel_and_quote(
            &self.symbol,
            &cancel_oids,
            &new_quotes,
            allow_alo_slide,
        )?;
        let (resp, raw, rtt_ms) = match self.post_order_raw(&payload).await {
            Ok(res) => res,
            Err(e) => {
                self.mark_orders_unsynced("post_order_transport_or_parse_error");
                tracing::warn!(
                    error = %e,
                    "POST /order transport/parse failed; marking orders_unsynced until REST reconcile"
                );
                return Err(e);
            }
        };

        self.apply_batch_order_response(&cancel_oids, &new_quotes, &resp, &raw);
        Ok(Some((resp, raw, rtt_ms)))
    }

    /// 独立 REST 逃生舱全撤（走专享 cancel_bucket，用于风控/断流/超挂单上限/优雅退出）
    pub async fn cancel_all_rest(&mut self, reason: &str) -> Result<(OrderResponse, Value, f64)> {
        let _ = self.cancel_bucket.try_acquire(1.0);
        tracing::warn!(
            reason,
            symbol = %self.symbol,
            local_live_orders = self.live_orders.len(),
            exchange_open_orders = self.observed_exchange_open_orders,
            "triggering REST cancel_all escape hatch"
        );
        let payload = self.signer.sign_cancel_all(&self.symbol)?;
        let (resp, raw, rtt_ms) = self.post_order_raw(&payload).await?;
        if resp.status == "ok" {
            self.live_orders.clear();
            self.observed_exchange_open_orders = 0;
        } else {
            self.mark_orders_unsynced("cancel_all_status_not_ok");
            tracing::error!(
                reason,
                status = %resp.status,
                summary = %summarize_response_redacted(&raw),
                "REST cancel_all returned status != ok; keeping orders_unsynced"
            );
        }
        Ok((resp, raw, rtt_ms))
    }

    async fn post_order_raw(&self, payload: &Value) -> Result<(OrderResponse, Value, f64)> {
        let url = format!("{}/order", self.rest_base);
        let t0 = Instant::now();
        let raw: Value = self.http.post(&url).json(payload).send().await?.json().await?;
        let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let parsed: OrderResponse = serde_json::from_value(raw.clone())
            .with_context(|| format!("failed to parse OrderResponse: {}", raw))?;
        Ok((parsed, raw, rtt_ms))
    }

    /// 记录一笔已接受且仍在场上的订单。
    /// `signed_remaining` 缺省或为 0 时，方向和数量用提交的报价（`resting` 回执只有 oid）。
    fn note_accepted_open_order(
        &mut self,
        quote: &DesiredQuote,
        oid: String,
        signed_remaining: Option<SignedQty>,
        live_parsed: &mut usize,
        unexpected_or_missing_oid: &mut bool,
    ) {
        if oid.is_empty() {
            *unexpected_or_missing_oid = true;
            return;
        }
        let (is_buy, remaining_abs_sz) = match signed_remaining {
            Some(sz) if sz.abs() > 1e-12 => (!sz.is_sell(), sz.abs()),
            _ => (quote.is_buy, quote.size.abs()),
        };
        self.live_orders.insert(
            oid.clone(),
            LiveOrder {
                oid,
                is_buy,
                price: quote.price,
                remaining_abs_sz,
            },
        );
        *live_parsed += 1;
    }

    pub fn oids_by_side(&self, is_buy: bool) -> Vec<String> {
        self.live_orders
            .values()
            .filter(|o| o.is_buy == is_buy)
            .map(|o| o.oid.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Credentials;
    use crate::protocol::types::{AccountMargin, AccountOpenOrder, SignedQty};

    fn test_executor(max_open_orders: usize) -> BulkExecutor {
        let ex_cfg = ExchangeConfig {
            symbol: "US500-USD".into(),
            rest_base_url: "http://127.0.0.1:9".into(),
            ws_url: "ws://127.0.0.1:9".into(),
            enable_hl_ref: false,
            hl_ws_url: "ws://127.0.0.1:9".into(),
            hl_ref_coin: "xyz:SP500".into(),
        };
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
            max_open_orders: Some(max_open_orders),
            quote_actions_per_sec: 3.0,
            quote_burst: 10.0,
            cancel_reserve_actions_per_sec: 1.0,
            cancel_reserve_burst: 16.0,
        };
        let creds = Credentials {
            account_pubkey: "TestAccountPubkey".into(),
            signer_secret_b58: "TestSecretKey".into(),
        };
        let signer = Arc::new(BulkSigner::new(&creds).unwrap());
        BulkExecutor::new(&ex_cfg, &risk_cfg, max_open_orders, signer).unwrap()
    }

    fn mk_open_order(oid: &str, signed_sz: f64, px: f64) -> AccountOpenOrder {
        AccountOpenOrder {
            symbol: "US500-USD".into(),
            order_id: oid.into(),
            price: px,
            original_size: SignedQty(signed_sz),
            size: SignedQty(signed_sz),
            filled_size: 0.0,
            order_type: Some("limit".into()),
            tif: Some("ALO".into()),
            status: Some("working".into()),
            iso: false,
            iso_pubkey: None,
        }
    }

    fn mk_account(orders: Vec<AccountOpenOrder>) -> FullAccountData {
        FullAccountData {
            kind: Some("MasterEOA".into()),
            margin: AccountMargin::default(),
            positions: vec![],
            open_orders: orders,
            leverage_settings: vec![],
        }
    }

    fn sample_quote(is_buy: bool) -> DesiredQuote {
        DesiredQuote {
            is_buy,
            price: if is_buy { 7350.0 } else { 7350.5 },
            size: 0.01,
            reduce_only: false,
        }
    }

    #[tokio::test]
    async fn empty_or_fewer_ws_snapshot_preserves_live_orders_and_blocks_new_quotes() {
        let mut exec = test_executor(4);
        let rest_acct = mk_account(vec![
            mk_open_order("oid_bid_1", 0.01, 7350.0),
            mk_open_order("oid_ask_1", -0.01, 7350.5),
        ]);
        exec.reconcile_open_orders(&rest_acct);
        assert_eq!(exec.live_orders.len(), 2);
        assert!(exec.can_submit_new_quotes());

        // 空的 WS accountSnapshot 不得 clear 本地 live_orders，且必须标为 unsynced 阻止新挂
        exec.observe_ws_open_orders(&mk_account(vec![]));
        assert_eq!(exec.live_orders.len(), 2);
        assert!(exec.is_orders_unsynced());
        assert!(!exec.can_submit_new_quotes());

        // 未完成 REST 对账前，execute_batch_quote 不得发送新单
        let res = exec
            .execute_batch_quote(vec![], vec![sample_quote(true)], false)
            .await
            .unwrap();
        assert!(res.is_none());

        // 少于本地数量的 WS accountSnapshot 同样不得 clear，且保持 unsynced
        exec.observe_ws_open_orders(&mk_account(vec![mk_open_order("oid_bid_1", 0.01, 7350.0)]));
        assert_eq!(exec.live_orders.len(), 2);
        assert!(exec.is_orders_unsynced());
    }

    #[test]
    fn rest_full_account_authoritatively_rebuilds_live_orders_and_clears_unsynced() {
        let mut exec = test_executor(4);
        exec.live_orders.insert(
            "stale_oid".into(),
            LiveOrder {
                oid: "stale_oid".into(),
                is_buy: true,
                price: 7349.0,
                remaining_abs_sz: 0.01,
            },
        );
        exec.mark_orders_unsynced("ws_snapshot_fewer_open_orders");
        assert!(!exec.can_submit_new_quotes());

        let rest_acct = mk_account(vec![mk_open_order("rest_oid_1", -0.01, 7351.0)]);
        exec.reconcile_open_orders(&rest_acct);
        assert_eq!(exec.live_orders.len(), 1);
        assert!(exec.live_orders.contains_key("rest_oid_1"));
        assert!(!exec.live_orders.contains_key("stale_oid"));
        assert!(!exec.is_orders_unsynced());
        assert!(exec.can_submit_new_quotes());
    }

    #[tokio::test]
    async fn open_orders_exceeding_cap_blocks_new_quotes() {
        // levels_per_side = 1 -> cap = 2 * 1 + 2 = 4
        let mut exec = test_executor(4);
        let five_orders: Vec<AccountOpenOrder> = (0..5)
            .map(|i| mk_open_order(&format!("oid_{i}"), 0.01, 7350.0 - i as f64 * 0.1))
            .collect();

        // WS 观测到 5 个挂单 > cap(4) -> 触发超限并禁止新挂
        exec.observe_ws_open_orders(&mk_account(five_orders.clone()));
        assert!(exec.is_open_order_cap_exceeded());
        assert!(!exec.can_submit_new_quotes());

        let res = exec
            .execute_batch_quote(vec![], vec![sample_quote(true)], false)
            .await
            .unwrap();
        assert!(res.is_none());

        // REST 对账后若仍超过 cap(4)，保持停止新挂
        exec.reconcile_open_orders(&mk_account(five_orders));
        assert!(exec.is_open_order_cap_exceeded());
        assert!(exec.is_orders_unsynced());
        assert!(!exec.can_submit_new_quotes());
    }

    #[tokio::test]
    async fn missing_working_oid_in_response_marks_unsynced_and_blocks_new_quotes() {
        let mut exec = test_executor(4);
        let quotes = vec![sample_quote(true)];

        // 场景 A: 顶层 ok，但 statuses 里是非预期变体（解析不到 Working oid）
        let raw_unexpected = json!({
            "status": "ok",
            "response": {
                "type": "order",
                "data": { "statuses": [ { "accepted": { "seq": 1 } } ] }
            }
        });
        let resp_unexpected: OrderResponse = serde_json::from_value(raw_unexpected.clone()).unwrap();
        exec.apply_batch_order_response(&[], &quotes, &resp_unexpected, &raw_unexpected);
        assert!(exec.is_orders_unsynced());
        assert!(!exec.can_submit_new_quotes());
        assert!(exec
            .execute_batch_quote(vec![], quotes.clone(), false)
            .await
            .unwrap()
            .is_none());

        // REST 对账恢复后可继续；再测场景 B：working 缺少 oid
        exec.reconcile_open_orders(&mk_account(vec![]));
        assert!(exec.can_submit_new_quotes());

        let raw_missing_oid = json!({
            "status": "ok",
            "response": {
                "type": "order",
                "data": { "statuses": [ { "working": { "filledSz": 0.0, "remainingSz": 0.01 } } ] }
            }
        });
        let resp_missing_oid: OrderResponse =
            serde_json::from_value(raw_missing_oid.clone()).unwrap();
        exec.apply_batch_order_response(&[], &quotes, &resp_missing_oid, &raw_missing_oid);
        assert!(exec.is_orders_unsynced());
        assert!(!exec.can_submit_new_quotes());
        assert!(exec.live_orders.is_empty());
    }

    fn apply_ok(exec: &mut BulkExecutor, quotes: &[DesiredQuote], statuses: Value) {
        let raw = json!({
            "status": "ok",
            "response": {
                "type": "order",
                "data": { "statuses": statuses }
            }
        });
        let resp: OrderResponse = serde_json::from_value(raw.clone()).unwrap();
        exec.apply_batch_order_response(&[], quotes, &resp, &raw);
    }

    #[test]
    fn resting_place_ack_records_both_sides_and_stays_synced() {
        let mut exec = test_executor(4);
        let quotes = vec![sample_quote(true), sample_quote(false)];
        apply_ok(
            &mut exec,
            &quotes,
            json!([
                {"resting": {"oid": "bid_oid"}},
                {"resting": {"oid": "ask_oid"}}
            ]),
        );

        assert!(!exec.is_orders_unsynced());
        assert!(exec.can_submit_new_quotes());
        assert_eq!(exec.live_orders.len(), 2);

        let bid = exec.live_orders.get("bid_oid").unwrap();
        assert!(bid.is_buy);
        assert!((bid.price - 7350.0).abs() < 1e-9);
        assert!((bid.remaining_abs_sz - 0.01).abs() < 1e-12);

        let ask = exec.live_orders.get("ask_oid").unwrap();
        assert!(!ask.is_buy);
        assert!((ask.price - 7350.5).abs() < 1e-9);
        assert!((ask.remaining_abs_sz - 0.01).abs() < 1e-12);

        let mut bids = exec.oids_by_side(true);
        let mut asks = exec.oids_by_side(false);
        bids.sort();
        asks.sort();
        assert_eq!(bids, vec!["bid_oid".to_string()]);
        assert_eq!(asks, vec!["ask_oid".to_string()]);
    }

    #[test]
    fn resting_and_other_open_statuses_record_live_oids() {
        let mut exec = test_executor(4);
        let quotes = vec![
            sample_quote(true),
            sample_quote(false),
            sample_quote(true),
            sample_quote(false),
        ];
        apply_ok(
            &mut exec,
            &quotes,
            json!([
                {"Resting": {"oid": "rest_buy"}},
                {"working": {"oid": "work_sell", "filledSz": -0.004, "remainingSz": -0.006, "vwap": 7350.5}},
                {"modified": {"oid": "mod_buy", "oldSz": 0.01, "newSz": 0.02}},
                {"triggered": {"oid": "trig_sell"}}
            ]),
        );

        assert!(!exec.is_orders_unsynced());
        assert_eq!(exec.live_orders.len(), 4);
        assert!(exec.live_orders.get("rest_buy").unwrap().is_buy);
        let work = exec.live_orders.get("work_sell").unwrap();
        assert!(!work.is_buy);
        assert!((work.remaining_abs_sz - 0.006).abs() < 1e-12);
        let modified = exec.live_orders.get("mod_buy").unwrap();
        assert!(modified.is_buy);
        assert!((modified.remaining_abs_sz - 0.02).abs() < 1e-12);
        let triggered = exec.live_orders.get("trig_sell").unwrap();
        assert!(!triggered.is_buy);
        assert!((triggered.remaining_abs_sz - 0.01).abs() < 1e-12);
    }

    #[test]
    fn resting_without_oid_still_marks_unsynced() {
        let mut exec = test_executor(4);
        let quotes = vec![sample_quote(true), sample_quote(false)];
        apply_ok(
            &mut exec,
            &quotes,
            json!([
                {"resting": {"oid": "bid_oid"}},
                {"resting": {}}
            ]),
        );
        assert!(exec.is_orders_unsynced());
        assert!(!exec.can_submit_new_quotes());
        assert_eq!(exec.unsynced_reason(), Some("order_response_missing_working_oid"));
        assert!(exec.live_orders.contains_key("bid_oid"));
        assert_eq!(exec.live_orders.len(), 1);
    }

    #[test]
    fn rejected_crossing_beside_resting_does_not_mark_unsynced() {
        let mut exec = test_executor(4);
        let quotes = vec![sample_quote(true), sample_quote(false)];
        apply_ok(
            &mut exec,
            &quotes,
            json!([
                {"resting": {"oid": "bid_oid"}},
                {"rejectedCrossing": {"oid": "ask_crossed"}}
            ]),
        );
        assert!(!exec.is_orders_unsynced());
        assert!(exec.can_submit_new_quotes());
        assert_eq!(exec.live_orders.len(), 1);
        assert!(exec.live_orders.contains_key("bid_oid"));
        assert!(exec.oids_by_side(false).is_empty());
    }
}
