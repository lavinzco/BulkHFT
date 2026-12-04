use crate::config::AppConfig;
use crate::execution::bulk_exec::BulkExecutor;
use crate::protocol::types::BookPayload;
use crate::strategy::quote_engine::DesiredQuote;
use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio_tungstenite::{connect_async, tungstenite::Message};

pub async fn run_probe_once(
    cfg: &AppConfig,
    exec: &mut BulkExecutor,
    account_pubkey: &str,
) -> Result<()> {
    tracing::info!("=== [PROBE 1/5] Fetching /exchangeInfo ===");
    let (rules, raw_info) = exec.fetch_market_rules().await?;
    tracing::info!(?rules, raw_symbol_info = %raw_info, "market rules loaded");

    tracing::info!("=== [PROBE 2/5] Querying POST /account (fullAccount) ===");
    let (acct, raw_acct) = exec.fetch_full_account().await?;
    tracing::info!(
        total_margin = acct.margin.total_margin,
        transferable = acct.margin.transferable_balance,
        open_orders = acct.open_orders.len(),
        positions = acct.positions.len(),
        raw = %raw_acct,
        "fullAccount verified"
    );

    tracing::info!("=== [PROBE 3/5] Connecting WS (l2Snapshot + Account Stream) ===");
    let (ws, _) = connect_async(&cfg.exchange.ws_url).await?;
    let (mut write, mut read) = ws.split();

    let sub = json!({
        "method": "subscribe",
        "subscription": [
            { "type": "l2Snapshot", "symbol": cfg.exchange.symbol },
            { "type": "account", "user": account_pubkey }
        ]
    });
    write.send(Message::Text(sub.to_string())).await?;

    let mut best_bid = None;
    let mut got_acct_snapshot = false;

    while best_bid.is_none() || !got_acct_snapshot {
        let msg = read
            .next()
            .await
            .context("WS closed before probe ready")??;
        let Message::Text(txt) = msg else { continue };
        let v: Value = serde_json::from_str(&txt)?;
        let ty = v.get("type").and_then(Value::as_str).unwrap_or("");

        if ty == "subscriptionResponse" {
            tracing::info!(raw = %v, "received subscriptionResponse (still waiting accountSnapshot)");
            continue;
        }
        if ty == "account" {
            if v.get("data").and_then(|d| d.get("accountSnapshot")).is_some()
                || txt.contains("accountSnapshot")
            {
                tracing::info!(raw = %v, "received accountSnapshot");
                got_acct_snapshot = true;
            }
        }
        if let Some(book_val) = v.get("data").and_then(|d| d.get("book")) {
            if let Ok(book) = serde_json::from_value::<BookPayload>(book_val.clone()) {
                if let Some(first) = book.levels[0].first() {
                    best_bid = Some(first.px_sz().0);
                }
            }
        }
    }

    let bid_px = rules.round_bid_px(best_bid.unwrap() * (1.0 - 50.0 / 10_000.0));
    let min_notional = rules.min_notional.max(55.0);
    let sz = rules.round_size_up(min_notional / bid_px);

    tracing::info!(
        bid_px,
        sz,
        notional = bid_px * sz,
        "=== [PROBE 4/5] Placing passive ALO probe order (-50 bps) ==="
    );
    let probe_quote = DesiredQuote {
        is_buy: true,
        price: bid_px,
        size: sz,
        reduce_only: false,
    };

    if let Some((resp, raw, rtt_ms)) = exec
        .execute_batch_quote(vec![], vec![probe_quote], false)
        .await?
    {
        tracing::info!(rtt_ms, status = %resp.status, raw = %raw, "ALO place response");
    }

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(Ok(Message::Text(txt)))) =
            tokio::time::timeout(std::time::Duration::from_millis(200), read.next()).await
        {
            if txt.contains("\"account\"") {
                tracing::info!(ws_account_msg = %txt, "observed Account Stream event");
            }
        }
    }

    tracing::info!("=== [PROBE 5/5] Sending REST cancel_all & verifying clean state ===");
    let (cxa_resp, cxa_raw, cxa_rtt) = exec.cancel_all_rest("probe_once_cleanup").await?;
    tracing::info!(cxa_rtt, status = %cxa_resp.status, raw = %cxa_raw, "cancel_all response");

    let (post_acct, _) = exec.fetch_full_account().await?;
    tracing::info!(
        remaining_open_orders = post_acct.open_orders.len(),
        "probe completed cleanly"
    );
    Ok(())
}
