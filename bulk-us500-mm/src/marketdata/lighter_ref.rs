use crate::marketdata::hl_ref::HlBboSample;
use crate::marketdata::orderbook::{from_px_key, to_px_key};
use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio_tungstenite::{connect_async, tungstenite::Message};

/// 从 Lighter `/api/v1/orderBookDetails` 响应中动态解析目标 symbol 的 active market_id（严禁硬编码）
pub fn parse_lighter_market_id(raw: &Value, target_symbol: &str) -> Result<u64> {
    let list = raw
        .get("order_book_details")
        .and_then(Value::as_array)
        .context("missing order_book_details array in Lighter response")?;

    let entry = list
        .iter()
        .find(|m| {
            let sym_ok = m
                .get("symbol")
                .and_then(Value::as_str)
                .map(|s| s.eq_ignore_ascii_case(target_symbol))
                .unwrap_or(false);
            let status_ok = m
                .get("status")
                .and_then(Value::as_str)
                .map(|s| s.eq_ignore_ascii_case("active"))
                .unwrap_or(true);
            sym_ok && status_ok
        })
        .with_context(|| format!("active Lighter symbol '{}' not found", target_symbol))?;

    entry
        .get("market_id")
        .and_then(Value::as_u64)
        .context("missing numeric market_id in Lighter orderBookDetails")
}

/// 轻量 Lighter 本地订单簿（仅用于提取慢参考中价，带 begin_nonce 断层校验）
#[derive(Debug, Default)]
pub struct LighterRefBook {
    bids: BTreeMap<i64, f64>,
    asks: BTreeMap<i64, f64>,
    last_nonce: Option<i64>,
    initialized: bool,
}

impl LighterRefBook {
    pub fn clear(&mut self) {
        self.bids.clear();
        self.asks.clear();
        self.last_nonce = None;
        self.initialized = false;
    }

    pub fn apply_snapshot(&mut self, ob: &Value) {
        self.bids.clear();
        self.asks.clear();
        Self::apply_side(&mut self.bids, ob.get("bids"), true);
        Self::apply_side(&mut self.asks, ob.get("asks"), true);
        self.last_nonce = ob.get("nonce").and_then(Value::as_i64);
        self.initialized = true;
    }

    /// 返回 false 表示发生 begin_nonce 断层，调用方必须重订快照
    pub fn apply_delta(&mut self, ob: &Value) -> bool {
        if !self.initialized {
            return false;
        }
        let begin_nonce = ob.get("begin_nonce").and_then(Value::as_i64);
        if let (Some(prev), Some(begin)) = (self.last_nonce, begin_nonce) {
            if begin != prev {
                return false;
            }
        }
        Self::apply_side(&mut self.bids, ob.get("bids"), false);
        Self::apply_side(&mut self.asks, ob.get("asks"), false);
        if let Some(n) = ob.get("nonce").and_then(Value::as_i64) {
            self.last_nonce = Some(n);
        }
        true
    }

    fn apply_side(side: &mut BTreeMap<i64, f64>, levels: Option<&Value>, is_snapshot: bool) {
        let Some(arr) = levels.and_then(Value::as_array) else {
            return;
        };
        for lvl in arr {
            let px = parse_num(lvl.get("price"));
            let sz = parse_num(lvl.get("size"));
            let (Some(px), Some(sz)) = (px, sz) else {
                continue;
            };
            if px <= 0.0 {
                continue;
            }
            let k = to_px_key(px);
            if sz <= 0.0 {
                if !is_snapshot {
                    side.remove(&k);
                }
            } else {
                side.insert(k, sz);
            }
        }
    }

    pub fn mid_px(&self) -> Option<f64> {
        if !self.initialized {
            return None;
        }
        let (&bid_k, _) = self.bids.iter().next_back()?;
        let (&ask_k, _) = self.asks.iter().next()?;
        if bid_k >= ask_k {
            return None;
        }
        Some(0.5 * (from_px_key(bid_k) + from_px_key(ask_k)))
    }
}

fn parse_num(v: Option<&Value>) -> Option<f64> {
    let v = v?;
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
}

async fn fetch_lighter_market_id(client: &Client, rest_url: &str, symbol: &str) -> Result<u64> {
    let raw: Value = client
        .get(rest_url)
        .header("User-Agent", "bulk-us500-mm/0.1")
        .send()
        .await?
        .json()
        .await?;
    parse_lighter_market_id(&raw, symbol)
}

/// 启动只读 Lighter US500 慢基差参考协程（动态查 market_id，复用 HlBboSample 与既有 BasisTracker）
pub fn spawn_lighter_ref_task(
    rest_details_url: String,
    ws_url: String,
    symbol: String,
) -> watch::Receiver<Option<HlBboSample>> {
    let (tx, rx) = watch::channel(None);

    tokio::spawn(async move {
        let http = match Client::builder().timeout(Duration::from_secs(8)).build() {
            Ok(c) => c,
            Err(e) => {
                tracing::error!(error = %e, "failed to build HTTP client for Lighter ref");
                return;
            }
        };

        let mut book = LighterRefBook::default();

        loop {
            let market_id = match fetch_lighter_market_id(&http, &rest_details_url, &symbol).await {
                Ok(id) => id,
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        symbol = %symbol,
                        "Lighter orderBookDetails lookup failed, retrying in 5s"
                    );
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
            };

            let ob_channel = format!("order_book/{market_id}");
            book.clear();

            match connect_async(&ws_url).await {
                Ok((ws, _)) => {
                    let (mut write, mut read) = ws.split();
                    let sub = json!({
                        "type": "subscribe",
                        "channel": ob_channel
                    });
                    if write.send(Message::Text(sub.to_string())).await.is_err() {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        continue;
                    }
                    tracing::info!(
                        symbol = %symbol,
                        market_id,
                        "connected read-only Lighter slow reference feed"
                    );

                    let mut ping = tokio::time::interval(Duration::from_secs(30));
                    loop {
                        tokio::select! {
                            _ = ping.tick() => {
                                let hb = json!({"type": "ping"});
                                if write.send(Message::Text(hb.to_string())).await.is_err() {
                                    break;
                                }
                            }
                            msg = read.next() => {
                                match msg {
                                    Some(Ok(Message::Text(txt))) => {
                                        let Ok(v) = serde_json::from_str::<Value>(&txt) else {
                                            continue;
                                        };
                                        let ty = v.get("type").and_then(Value::as_str).unwrap_or("");
                                        if ty == "ping" {
                                            let pong = json!({"type": "pong"});
                                            if write.send(Message::Text(pong.to_string())).await.is_err() {
                                                break;
                                            }
                                            continue;
                                        }
                                        if ty == "subscribed/order_book" {
                                            if let Some(ob) = v.get("order_book") {
                                                book.apply_snapshot(ob);
                                                if let Some(mid) = book.mid_px() {
                                                    let _ = tx.send(Some(HlBboSample {
                                                        mid_px: mid,
                                                        recv_at: Instant::now(),
                                                    }));
                                                }
                                            }
                                        } else if ty == "update/order_book" {
                                            if let Some(ob) = v.get("order_book") {
                                                if !book.apply_delta(ob) {
                                                    tracing::warn!(
                                                        symbol = %symbol,
                                                        market_id,
                                                        "Lighter ref order_book nonce gap; resubscribing"
                                                    );
                                                    book.clear();
                                                    let unsub = json!({"type": "unsubscribe", "channel": ob_channel});
                                                    let resub = json!({"type": "subscribe", "channel": ob_channel});
                                                    if write.send(Message::Text(unsub.to_string())).await.is_err()
                                                        || write.send(Message::Text(resub.to_string())).await.is_err()
                                                    {
                                                        break;
                                                    }
                                                    continue;
                                                }
                                                if let Some(mid) = book.mid_px() {
                                                    let _ = tx.send(Some(HlBboSample {
                                                        mid_px: mid,
                                                        recv_at: Instant::now(),
                                                    }));
                                                }
                                            }
                                        }
                                    }
                                    Some(Ok(Message::Ping(p))) => {
                                        if write.send(Message::Pong(p)).await.is_err() {
                                            break;
                                        }
                                    }
                                    Some(Err(_)) | None | Some(Ok(Message::Close(_))) => break,
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "Lighter slow ref WS connect failed, retrying");
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });

    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_active_us500_market_id_dynamically() {
        let raw = json!({
            "order_book_details": [
                {"symbol": "BTC", "market_id": 1, "status": "active"},
                {"symbol": "US500", "market_id": 180, "status": "active"}
            ]
        });
        assert_eq!(parse_lighter_market_id(&raw, "US500").unwrap(), 180);
        assert_eq!(parse_lighter_market_id(&raw, "us500").unwrap(), 180);
        assert!(parse_lighter_market_id(&raw, "UNKNOWN").is_err());
    }

    #[test]
    fn lighter_ref_book_applies_snapshot_delta_and_detects_nonce_gap() {
        let mut ob = LighterRefBook::default();
        ob.apply_snapshot(&json!({
            "nonce": 100,
            "bids": [{"price": "7275.3", "size": "11.41847"}],
            "asks": [{"price": "7276.7", "size": "0.75"}]
        }));
        assert!((ob.mid_px().unwrap() - 7276.0).abs() < 1e-6);

        // 连续 begin_nonce == 100 -> 正常更新
        assert!(ob.apply_delta(&json!({
            "begin_nonce": 100,
            "nonce": 101,
            "bids": [{"price": "7275.4", "size": "0.02"}],
            "asks": []
        })));
        assert!((ob.mid_px().unwrap() - 7276.05).abs() < 1e-6);

        // begin_nonce 跳号 -> 返回 false 触发重订
        assert!(!ob.apply_delta(&json!({
            "begin_nonce": 105,
            "nonce": 106,
            "bids": [],
            "asks": []
        })));
    }
}
