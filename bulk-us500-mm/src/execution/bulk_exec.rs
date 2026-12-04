use crate::config::{ExchangeConfig, RiskConfig};
use crate::execution::signer::BulkSigner;
use crate::protocol::types::{
    FullAccountData, FullAccountEnvelope, MarketRules, OrderActionStatus, OrderResponse,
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

pub struct BulkExecutor {
    http: Client,
    rest_base: String,
    symbol: String,
    signer: Arc<BulkSigner>,
    quote_bucket: TokenBucket,
    cancel_bucket: TokenBucket,
    pub live_orders: HashMap<String, LiveOrder>,
}

impl BulkExecutor {
    pub fn new(
        ex_cfg: &ExchangeConfig,
        risk_cfg: &RiskConfig,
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
        })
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

    /// 从 fullAccount 重建本地活单缓存（统一将 openOrders[].orderId 映射为内部 oid 键）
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
    }

    /// 常规批量改单（消耗 quote_bucket；超限时静默跳过，绝不挤占撤单桶）
    pub async fn execute_batch_quote(
        &mut self,
        cancel_oids: Vec<String>,
        new_quotes: Vec<DesiredQuote>,
        allow_alo_slide: bool,
    ) -> Result<Option<(OrderResponse, Value, f64)>> {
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
        let (resp, raw, rtt_ms) = self.post_order_raw(&payload).await?;

        // 鉴权/协议级错误在 HTTP 200 时也会通过 status == "error" 返回
        if resp.status != "ok" {
            tracing::error!(raw = %raw, "POST /order returned status != ok");
            return Ok(Some((resp, raw, rtt_ms)));
        }

        for oid in &cancel_oids {
            self.live_orders.remove(oid);
        }
        if let Some(body) = &resp.response {
            for (idx, st_val) in body.data.statuses.iter().enumerate() {
                match OrderActionStatus::parse_value(st_val) {
                    OrderActionStatus::Working {
                        oid,
                        remaining_sz,
                        ..
                    } => {
                        let quote_idx = idx.saturating_sub(cancel_oids.len());
                        let px = new_quotes.get(quote_idx).map(|q| q.price).unwrap_or(0.0);
                        self.live_orders.insert(
                            oid.clone(),
                            LiveOrder {
                                oid,
                                is_buy: !remaining_sz.is_sell(),
                                price: px,
                                remaining_abs_sz: remaining_sz.abs(),
                            },
                        );
                    }
                    OrderActionStatus::RejectedCrossing { oid } => {
                        tracing::debug!(%oid, "ALO rejectedCrossing");
                    }
                    OrderActionStatus::RejectedRiskLimit { oid, reason }
                    | OrderActionStatus::RejectedInvalid { oid, reason } => {
                        tracing::warn!(%oid, ?reason, "order rejected by exchange");
                    }
                    OrderActionStatus::Error { message } => {
                        tracing::error!(%message, "action-level error in OrderResponse");
                    }
                    _ => {}
                }
            }
        }

        Ok(Some((resp, raw, rtt_ms)))
    }

    /// 独立 REST 逃生舱全撤（走专享 cancel_bucket，用于风控/断流/优雅退出）
    pub async fn cancel_all_rest(&mut self, reason: &str) -> Result<(OrderResponse, Value, f64)> {
        let _ = self.cancel_bucket.try_acquire(1.0);
        tracing::warn!(reason, symbol = %self.symbol, "triggering REST cancel_all escape hatch");
        let payload = self.signer.sign_cancel_all(&self.symbol)?;
        let (resp, raw, rtt_ms) = self.post_order_raw(&payload).await?;
        self.live_orders.clear();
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

    pub fn oids_by_side(&self, is_buy: bool) -> Vec<String> {
        self.live_orders
            .values()
            .filter(|o| o.is_buy == is_buy)
            .map(|o| o.oid.clone())
            .collect()
    }
}
