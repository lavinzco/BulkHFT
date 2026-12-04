mod config;
mod execution;
mod marketdata;
mod probe;
mod protocol;
mod risk;
mod strategy;
mod telemetry;

use anyhow::Result;
use clap::Parser;
use config::{AppConfig, Credentials};
use execution::{
    bulk_exec::{BulkExecutor, LiveOrder},
    signer::BulkSigner,
};
use futures_util::{SinkExt, StreamExt};
use marketdata::{
    hl_ref::{spawn_hl_ref_task, BasisTracker},
    orderbook::LocalOrderBook,
};
use protocol::types::{BookPayload, PublicTrade, WsFill, WsOrderUpdate};
use risk::guard::{RiskGuard, RiskVerdict};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use strategy::quote_engine::{
    compute_quotes, HysteresisState, InventoryState, RefBasisState, SideAction,
};
use telemetry::ledger::DualLedger;
use tokio::signal;
use tokio_tungstenite::{connect_async, tungstenite::Message};

#[derive(Parser)]
struct Cli {
    #[arg(long, default_value = "config.toml")]
    config: PathBuf,
    /// 启动单次小额实盘探针：验证签名、延迟、OrderResponse 与 Account Stream
    #[arg(long)]
    probe_once: bool,
}

fn now_unix_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) = signal::unix::signal(signal::unix::SignalKind::terminate()) {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

/// 注册全局 panic hook：进程崩溃瞬间同步通过独立 HTTP 连接发送 REST cxa 防裸奔
fn install_panic_cancel_hook(rest_base: String, symbol: String, signer: Arc<BulkSigner>) {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        eprintln!(
            "FATAL PANIC DETECTED: {} -> sending emergency REST cancel_all",
            info
        );
        if let Ok(payload) = signer.sign_cancel_all(&symbol) {
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                let url = format!("{}/order", rest_base.trim_end_matches('/'));
                let _ = rt.block_on(async {
                    let client = reqwest::Client::builder()
                        .timeout(Duration::from_secs(3))
                        .build()?;
                    let _ = client.post(&url).json(&payload).send().await;
                    Ok::<(), anyhow::Error>(())
                });
            }
        }
        default_hook(info);
    }));
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .json()
        .init();

    let cli = Cli::parse();
    let cfg = AppConfig::load(&cli.config)?;
    let creds = Credentials::from_env()?;
    let signer = Arc::new(BulkSigner::new(&creds)?);

    install_panic_cancel_hook(
        cfg.exchange.rest_base_url.clone(),
        cfg.exchange.symbol.clone(),
        Arc::clone(&signer),
    );

    let mut exec = BulkExecutor::new(&cfg.exchange, &cfg.risk, Arc::clone(&signer))?;

    if cli.probe_once {
        return probe::run_probe_once(&cfg, &mut exec, &creds.account_pubkey).await;
    }

    let (rules, _) = exec.fetch_market_rules().await?;
    tracing::info!(?rules, symbol = %cfg.exchange.symbol, "live sandbox engine starting");

    let hl_rx = if cfg.exchange.enable_hl_ref {
        Some(spawn_hl_ref_task(
            cfg.exchange.hl_ws_url.clone(),
            cfg.exchange.hl_ref_coin.clone(),
        ))
    } else {
        None
    };

    let mut book = LocalOrderBook::new();
    let mut basis_tracker = BasisTracker::new(cfg.risk.ref_basis_ema_secs);
    let mut guard = RiskGuard::new(cfg.risk.clone(), cfg.inventory.clone());
    let mut ledger = DualLedger::new(
        &cfg.telemetry.ledger_dir,
        cfg.telemetry.est_maker_rebate_bps,
    )?;
    let mut inv = InventoryState::default();
    let mut ref_basis = RefBasisState::default();
    let mut hyst = HysteresisState::default();

    // 基准保证金快照，用于计算纯交易小时/日盈亏
    let (init_acct, _) = exec.fetch_full_account().await?;
    let mut hour_start_equity = init_acct.margin.total_margin;
    let day_start_equity = init_acct.margin.total_margin;
    let mut last_hour_reset = Instant::now();
    let mut latest_equity = init_acct.margin.total_margin;

    // 断线自动重连 + 对账主循环
    loop {
        book.clear();
        hyst = HysteresisState::default();
        guard.set_account_reconciled(false);

        let _ = exec.cancel_all_rest("pre_connect_clean").await;
        if let Ok((acct, _)) = exec.fetch_full_account().await {
            exec.reconcile_open_orders(&acct);
            latest_equity = acct.margin.total_margin;
            sync_inventory(&cfg.exchange.symbol, &acct.positions, &mut inv);
        }

        let ws_conn = match connect_async(&cfg.exchange.ws_url).await {
            Ok((ws, _)) => ws,
            Err(e) => {
                tracing::error!(error = %e, "WS connect failed, retrying in 1s");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };

        let (mut ws_tx, mut ws_rx) = ws_conn.split();
        let sub = json!({
            "method": "subscribe",
            "subscription": [
                { "type": "l2Snapshot", "symbol": cfg.exchange.symbol },
                { "type": "l2Delta", "symbol": cfg.exchange.symbol },
                { "type": "trades", "symbol": cfg.exchange.symbol },
                { "type": "ticker", "symbol": cfg.exchange.symbol },
                { "type": "account", "user": creds.account_pubkey }
            ]
        });
        if let Err(e) = ws_tx.send(Message::Text(sub.to_string())).await {
            tracing::error!(error = %e, "WS subscribe failed");
            continue;
        }

        let mut quote_tick = tokio::time::interval(Duration::from_millis(250));
        let mut ping_tick = tokio::time::interval(Duration::from_secs(15));
        let mut got_account_snapshot = false;

        loop {
            tokio::select! {
                _ = shutdown_signal() => {
                    tracing::warn!("shutdown signal received, executing synchronous cancel_all");
                    let _ = exec.cancel_all_rest("graceful_shutdown").await;
                    ledger.flush_latency_quantiles();
                    return Ok(());
                }
                _ = ping_tick.tick() => {
                    if ws_tx.send(Message::Ping(vec![])).await.is_err() {
                        let _ = exec.cancel_all_rest("ws_ping_send_error").await;
                        break;
                    }
                }
                msg = ws_rx.next() => {
                    let now = Instant::now();
                    match msg {
                        Some(Ok(Message::Text(txt))) => {
                            book.mark_ws_heartbeat(now);
                            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                                handle_ws_message(
                                    &v,
                                    &cfg.exchange.symbol,
                                    now,
                                    &mut book,
                                    &mut exec,
                                    &mut inv,
                                    &mut ledger,
                                    &mut got_account_snapshot,
                                    &mut latest_equity,
                                );
                                if got_account_snapshot && book.is_initialized() {
                                    guard.set_account_reconciled(true);
                                }
                            }
                        }
                        Some(Ok(Message::Pong(_))) => {
                            book.mark_ws_heartbeat(now);
                        }
                        Some(Ok(Message::Ping(p))) => {
                            book.mark_ws_heartbeat(now);
                            let _ = ws_tx.send(Message::Pong(p)).await;
                        }
                        Some(Err(e)) => {
                            tracing::error!(error = %e, "BULK WS read error -> REST cancel_all");
                            let _ = exec.cancel_all_rest("ws_read_error").await;
                            break;
                        }
                        None | Some(Ok(Message::Close(_))) => {
                            tracing::warn!("BULK WS closed -> REST cancel_all");
                            let _ = exec.cancel_all_rest("ws_closed").await;
                            break;
                        }
                        _ => {}
                    }
                }
                _ = quote_tick.tick() => {
                    let now = Instant::now();
                    if last_hour_reset.elapsed() >= Duration::from_secs(3600) {
                        hour_start_equity = latest_equity;
                        last_hour_reset = now;
                    }

                    if let Some(tob) = book.top_of_book() {
                        ledger.poll_markouts(now, tob.mid_px);
                        if let Some(rx) = &hl_rx {
                            ref_basis = basis_tracker.update(tob.mid_px, *rx.borrow(), now);
                        }
                    }

                    let hourly_pnl = latest_equity - hour_start_equity;
                    let daily_pnl = latest_equity - day_start_equity;

                    match guard.evaluate(now, &book, &inv, &ref_basis, hourly_pnl, daily_pnl) {
                        RiskVerdict::CancelAllHardHalt(reason) => {
                            tracing::error!(reason, hourly_pnl, daily_pnl, "HARD HALT triggered");
                            let _ = exec.cancel_all_rest(reason).await;
                            ledger.flush_latency_quantiles();
                            return Ok(());
                        }
                        RiskVerdict::CancelAllCooldown(reason) => {
                            if !exec.live_orders.is_empty() {
                                let _ = exec.cancel_all_rest(reason).await;
                                hyst = HysteresisState::default();
                            }
                            continue;
                        }
                        RiskVerdict::Allow => {}
                    }

                    let Some(tob) = book.top_of_book() else { continue };
                    let (decision, next_hyst) = compute_quotes(
                        &tob,
                        &ref_basis,
                        &inv,
                        &rules,
                        &hyst,
                        &cfg.quote,
                        &cfg.inventory,
                        now_unix_ns(),
                    );
                    hyst = next_hyst;

                    let mut cancel_oids = Vec::new();
                    let mut new_quotes = Vec::new();

                    match decision.bid_action {
                        SideAction::Keep => {}
                        SideAction::CancelSide => cancel_oids.extend(exec.oids_by_side(true)),
                        SideAction::Replace(qs) => {
                            cancel_oids.extend(exec.oids_by_side(true));
                            new_quotes.extend(qs);
                        }
                    }
                    match decision.ask_action {
                        SideAction::Keep => {}
                        SideAction::CancelSide => cancel_oids.extend(exec.oids_by_side(false)),
                        SideAction::Replace(qs) => {
                            cancel_oids.extend(exec.oids_by_side(false));
                            new_quotes.extend(qs);
                        }
                    }

                    if !cancel_oids.is_empty() || !new_quotes.is_empty() {
                        match exec
                            .execute_batch_quote(cancel_oids, new_quotes, cfg.quote.allow_alo_slide)
                            .await
                        {
                            Ok(Some((_, _, rtt_ms))) => ledger.record_rtt(rtt_ms),
                            Ok(None) => {}
                            Err(e) => tracing::error!(error = %e, "execute_batch_quote failed"),
                        }
                    }
                }
            }
        }

        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

fn sync_inventory(
    symbol: &str,
    positions: &[protocol::types::AccountPosition],
    inv: &mut InventoryState,
) {
    let pos = positions.iter().find(|p| p.symbol == symbol && !p.iso);
    match pos {
        Some(p) => {
            let new_sz = p.size.raw();
            if new_sz > 0.0 && inv.net_size <= 0.0 {
                inv.long_held_since_ns = Some(now_unix_ns());
            } else if new_sz <= 0.0 {
                inv.long_held_since_ns = None;
            }
            inv.net_size = new_sz;
            inv.avg_entry_px = p.price;
        }
        None => {
            inv.net_size = 0.0;
            inv.avg_entry_px = 0.0;
            inv.long_held_since_ns = None;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_ws_message(
    v: &Value,
    symbol: &str,
    now: Instant,
    book: &mut LocalOrderBook,
    exec: &mut BulkExecutor,
    inv: &mut InventoryState,
    ledger: &mut DualLedger,
    got_account_snapshot: &mut bool,
    latest_equity: &mut f64,
) {
    let ty = v.get("type").and_then(Value::as_str).unwrap_or("");
    let data = v.get("data");

    match ty {
        "l2Snapshot" => {
            if let Some(b) = data.and_then(|d| d.get("book")) {
                if let Ok(payload) = serde_json::from_value::<BookPayload>(b.clone()) {
                    book.apply_snapshot(&payload, now);
                }
            }
        }
        "l2Delta" => {
            if let Some(b) = data.and_then(|d| d.get("book")) {
                if let Ok(payload) = serde_json::from_value::<BookPayload>(b.clone()) {
                    book.apply_delta(&payload, now);
                }
            }
        }
        "trades" => {
            // 原样记录公开 trades.side 供实盘与 fill.is_buy 对齐核验极性
            if let Some(arr) = data.and_then(|d| d.get("trades")).and_then(Value::as_array) {
                for item in arr {
                    if let Ok(tr) = serde_json::from_value::<PublicTrade>(item.clone()) {
                        tracing::debug!(
                            px = tr.px,
                            sz = tr.sz,
                            raw_side = tr.side,
                            time_ns = tr.time_ns(),
                            "public_trade"
                        );
                    }
                }
            }
        }
        "account" => {
            let Some(d) = data else { return };

            // 1. accountSnapshot（与 fullAccount 字段一致，外壳可能嵌套在 accountSnapshot 下）
            if let Some(snap) = d.get("accountSnapshot") {
                if let Ok(acct) =
                    serde_json::from_value::<protocol::types::FullAccountData>(snap.clone())
                {
                    exec.reconcile_open_orders(&acct);
                    sync_inventory(symbol, &acct.positions, inv);
                    *latest_equity = acct.margin.total_margin;
                    *got_account_snapshot = true;
                }
            } else if d.get("margin").is_some() && d.get("positions").is_some() {
                if let Ok(acct) =
                    serde_json::from_value::<protocol::types::FullAccountData>(d.clone())
                {
                    exec.reconcile_open_orders(&acct);
                    sync_inventory(symbol, &acct.positions, inv);
                    *latest_equity = acct.margin.total_margin;
                    *got_account_snapshot = true;
                }
            }

            // 2. orderUpdate（短键、oid、带符号 origSz/sz、非负 fillSz）
            if let Some(ou_val) = d.get("orderUpdate") {
                if let Ok(ou) = serde_json::from_value::<WsOrderUpdate>(ou_val.clone()) {
                    if ou.sym == symbol {
                        if ou.is_terminal() {
                            exec.live_orders.remove(&ou.oid);
                        } else {
                            exec.live_orders.insert(
                                ou.oid.clone(),
                                LiveOrder {
                                    oid: ou.oid,
                                    is_buy: !ou.sz.is_sell(),
                                    price: ou.px,
                                    remaining_abs_sz: ou.sz.abs(),
                                },
                            );
                        }
                    }
                }
            }

            // 3. fill（全称键、orderId、tradeId 幂等去重）
            if let Some(fill_val) = d.get("fill") {
                if let Ok(fill) = serde_json::from_value::<WsFill>(fill_val.clone()) {
                    if fill.symbol == symbol {
                        let mid = book.top_of_book().map(|t| t.mid_px).unwrap_or(fill.price);
                        ledger.on_fill(&fill, mid, now);

                        let delta = if fill.is_buy { fill.size } else { -fill.size };
                        let prev = inv.net_size;
                        inv.net_size += delta;
                        if inv.net_size > 0.0 && prev <= 0.0 {
                            inv.long_held_since_ns = Some(now_unix_ns());
                        } else if inv.net_size <= 0.0 {
                            inv.long_held_since_ns = None;
                        }
                    }
                }
            }
        }
        _ => {}
    }
}
