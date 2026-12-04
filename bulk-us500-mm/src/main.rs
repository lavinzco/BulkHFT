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
use protocol::types::{BookPayload, FullAccountData, PublicTrade, WsFill, WsOrderUpdate};
use risk::guard::{FlattenLogRecord, RiskGuard, RiskVerdict};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use strategy::quote_engine::{
    compute_quotes, HysteresisState, InventoryState, QuoteMode, RefBasisState, SideAction,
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

fn log_flatten_record(rec: &FlattenLogRecord, phase: &'static str) {
    tracing::warn!(
        phase,
        reason = rec.reason,
        symbol = %rec.symbol,
        net_size = rec.net_size,
        mid = rec.mid,
        notional_usd = rec.notional_usd,
        hard_cap_usd = rec.hard_cap_usd,
        threshold_usd = rec.threshold_usd,
        elapsed_secs = rec.elapsed_secs,
        account_equity_usd = ?rec.account_equity_usd,
        snapshot_margin_notional_usd = ?rec.snapshot_margin_notional_usd,
        "inventory hard-cap reduce-only flatten active"
    );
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
    let mut in_flatten_mode = false;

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
        in_flatten_mode = false;
        guard.set_account_reconciled(false);

        let _ = exec.cancel_all_rest("pre_connect_clean").await;
        if let Ok((acct, _)) = exec.fetch_full_account().await {
            exec.reconcile_open_orders(&acct);
            latest_equity = acct.margin.total_margin;
            sync_inventory(&cfg.exchange.symbol, &acct, &mut inv, "pre_connect_rest");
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

                    let mut verdict = guard.evaluate(now, &book, &inv, &ref_basis, hourly_pnl, daily_pnl);

                    // 首次进入硬上限强制减仓前：先全撤开仓单，并用 REST fullAccount 核对真实净仓后再决定挂减仓单还是 HardHalt
                    if let RiskVerdict::ReduceOnlyFlatten(reason) = verdict {
                        if !in_flatten_mode {
                            let local_net_before = inv.net_size;
                            let _ = exec.cancel_all_rest("enter_inventory_hard_cap_flatten").await;
                            hyst = HysteresisState::default();

                            match exec.fetch_full_account().await {
                                Ok((acct, _)) => {
                                    exec.reconcile_open_orders(&acct);
                                    latest_equity = acct.margin.total_margin;
                                    sync_inventory(&cfg.exchange.symbol, &acct, &mut inv, "pre_flatten_reconcile");
                                    if (local_net_before - inv.net_size).abs() > 1e-9 {
                                        tracing::warn!(
                                            symbol = %cfg.exchange.symbol,
                                            local_net_before,
                                            exchange_net_after = inv.net_size,
                                            "reconciled inventory drift before entering flatten mode"
                                        );
                                    }
                                    let refreshed_hourly_pnl = latest_equity - hour_start_equity;
                                    let refreshed_daily_pnl = latest_equity - day_start_equity;
                                    verdict = guard.evaluate(
                                        now,
                                        &book,
                                        &inv,
                                        &ref_basis,
                                        refreshed_hourly_pnl,
                                        refreshed_daily_pnl,
                                    );
                                }
                                Err(e) => {
                                    tracing::error!(
                                        error = %e,
                                        reason,
                                        symbol = %cfg.exchange.symbol,
                                        net_size = inv.net_size,
                                        "failed to reconcile fullAccount before flatten; deferring flatten orders"
                                    );
                                    continue;
                                }
                            }
                        }
                    }

                    let quote_mode = match verdict {
                        RiskVerdict::CancelAllHardHalt(reason) => {
                            let mid = book.top_of_book().map(|t| t.mid_px).unwrap_or(0.0);
                            let notional_usd = (inv.net_size * mid).abs();
                            tracing::error!(
                                reason,
                                symbol = %cfg.exchange.symbol,
                                net_size = inv.net_size,
                                mid,
                                notional_usd,
                                hard_cap_usd = cfg.inventory.hard_cap_usd,
                                threshold_usd = guard.hard_cap_threshold_usd(),
                                elapsed_secs = guard.flatten_elapsed_secs(now),
                                account_equity_usd = ?inv.account_equity_usd,
                                snapshot_margin_notional_usd = ?inv.snapshot_margin_notional_usd,
                                hourly_pnl,
                                daily_pnl,
                                "HARD HALT triggered"
                            );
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
                        RiskVerdict::ReduceOnlyFlatten(reason) => {
                            let Some(tob) = book.top_of_book() else { continue };
                            if !in_flatten_mode {
                                in_flatten_mode = true;
                                let rec = guard.build_flatten_log(
                                    reason,
                                    &cfg.exchange.symbol,
                                    &tob,
                                    &inv,
                                    now,
                                );
                                log_flatten_record(&rec, "enter");
                                guard.mark_flatten_logged(now);
                            } else if guard.should_log_flatten(now) {
                                let rec = guard.build_flatten_log(
                                    reason,
                                    &cfg.exchange.symbol,
                                    &tob,
                                    &inv,
                                    now,
                                );
                                log_flatten_record(&rec, "periodic");
                                guard.mark_flatten_logged(now);
                            }
                            QuoteMode::ForceReduceOnly
                        }
                        RiskVerdict::Allow => {
                            if in_flatten_mode {
                                let mid = book.top_of_book().map(|t| t.mid_px).unwrap_or(0.0);
                                tracing::info!(
                                    symbol = %cfg.exchange.symbol,
                                    net_size = inv.net_size,
                                    mid,
                                    notional_usd = (inv.net_size * mid).abs(),
                                    hard_cap_usd = cfg.inventory.hard_cap_usd,
                                    soft_cap_usd = cfg.inventory.hard_cap_usd * cfg.inventory.soft_cap_ratio,
                                    "inventory recovered below soft_cap_ratio; resuming normal two-sided quoting"
                                );
                                in_flatten_mode = false;
                                hyst = HysteresisState::default();
                            }
                            QuoteMode::Normal
                        }
                    };

                    let Some(tob) = book.top_of_book() else { continue };
                    let (decision, next_hyst) = compute_quotes(
                        &tob,
                        &ref_basis,
                        &inv,
                        &rules,
                        &hyst,
                        &cfg.quote,
                        &cfg.inventory,
                        quote_mode,
                        now_unix_ns(),
                    );
                    hyst = next_hyst;

                    if decision.reason == "hard_cap_flatten_below_min_notional" {
                        if !exec.live_orders.is_empty() {
                            let _ = exec.cancel_all_rest("flatten_below_min_notional").await;
                        }
                        if guard.should_log_flatten(now) {
                            tracing::warn!(
                                reason = decision.reason,
                                symbol = %cfg.exchange.symbol,
                                net_size = inv.net_size,
                                mid = tob.mid_px,
                                notional_usd = (inv.net_size * tob.mid_px).abs(),
                                min_notional_usd = rules.min_notional,
                                hard_cap_usd = cfg.inventory.hard_cap_usd,
                                threshold_usd = guard.hard_cap_threshold_usd(),
                                elapsed_secs = guard.flatten_elapsed_secs(now),
                                "remaining position below minNotional; holding flat orders pending reconciliation/timeout"
                            );
                            guard.mark_flatten_logged(now);
                        }
                        continue;
                    }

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
    acct: &FullAccountData,
    inv: &mut InventoryState,
    source: &'static str,
) {
    let mut cross_sum = 0.0_f64;
    let mut cross_entry_px = 0.0_f64;
    let mut found_cross = false;
    let mut has_other = false;

    for p in &acct.positions {
        if p.symbol == symbol && !p.iso {
            cross_sum += p.size.raw();
            cross_entry_px = p.price;
            found_cross = true;
        } else if p.size.abs() > 1e-12 {
            has_other = true;
            if p.symbol == symbol && p.iso {
                tracing::warn!(
                    source,
                    symbol = %p.symbol,
                    iso_size = p.size.raw(),
                    iso_pubkey = ?p.iso_pubkey,
                    "observed isolated position on managed symbol (engine only quotes cross)"
                );
            }
        }
    }

    if found_cross && cross_sum.abs() > 1e-12 {
        if cross_sum > 0.0 && inv.net_size <= 0.0 {
            inv.long_held_since_ns = Some(now_unix_ns());
        } else if cross_sum <= 0.0 {
            inv.long_held_since_ns = None;
        }
        inv.net_size = cross_sum;
        inv.avg_entry_px = cross_entry_px;
        inv.snapshot_net_size = Some(cross_sum);
    } else {
        inv.net_size = 0.0;
        inv.avg_entry_px = 0.0;
        inv.long_held_since_ns = None;
        inv.snapshot_net_size = Some(0.0);
    }

    inv.account_equity_usd = Some(acct.margin.total_margin);
    inv.snapshot_margin_notional_usd = Some(acct.margin.notional);
    inv.has_other_positions = has_other;
    inv.snapshot_synced = true;

    tracing::info!(
        source,
        symbol,
        net_size = inv.net_size,
        avg_entry_px = inv.avg_entry_px,
        total_margin = acct.margin.total_margin,
        margin_notional = acct.margin.notional,
        has_other_positions = has_other,
        open_orders = acct.open_orders.len(),
        "inventory synced from account snapshot"
    );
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
                if let Ok(acct) = serde_json::from_value::<FullAccountData>(snap.clone()) {
                    exec.reconcile_open_orders(&acct);
                    sync_inventory(symbol, &acct, inv, "ws_account_snapshot");
                    *latest_equity = acct.margin.total_margin;
                    *got_account_snapshot = true;
                }
            } else if d.get("margin").is_some() && d.get("positions").is_some() {
                if let Ok(acct) = serde_json::from_value::<FullAccountData>(d.clone()) {
                    exec.reconcile_open_orders(&acct);
                    sync_inventory(symbol, &acct, inv, "ws_account_snapshot");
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

            // 3. fill（全称键、orderId、tradeId 幂等去重；仅对首次成交累加库存）
            if let Some(fill_val) = d.get("fill") {
                if let Ok(fill) = serde_json::from_value::<WsFill>(fill_val.clone()) {
                    if fill.symbol == symbol {
                        let mid = book.top_of_book().map(|t| t.mid_px).unwrap_or(fill.price);
                        if ledger.on_fill(&fill, mid, now) {
                            let delta = if fill.is_buy {
                                fill.size.abs()
                            } else {
                                -fill.size.abs()
                            };
                            let prev = inv.net_size;
                            inv.net_size += delta;
                            inv.snapshot_synced = false;
                            if inv.net_size > 0.0 && prev <= 0.0 {
                                inv.long_held_since_ns = Some(now_unix_ns());
                            } else if inv.net_size <= 0.0 {
                                inv.long_held_since_ns = None;
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
}
