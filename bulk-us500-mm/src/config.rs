use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::Path;

#[derive(Debug, Clone, Deserialize)]
pub struct AppConfig {
    pub exchange: ExchangeConfig,
    pub quote: QuoteConfig,
    pub inventory: InventoryConfig,
    pub risk: RiskConfig,
    pub telemetry: TelemetryConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ExchangeConfig {
    pub symbol: String,
    pub rest_base_url: String,
    pub ws_url: String,
    pub enable_hl_ref: bool,
    pub hl_ws_url: String,
    pub hl_ref_coin: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct QuoteConfig {
    pub min_spread_bps: f64,
    pub levels_per_side: usize,
    pub level_notional_usd: f64,
    pub level_step_bps: f64,
    pub base_edge_offset_bps: f64,
    pub price_hysteresis_bps: f64,
    pub size_hysteresis_ratio: f64,
    pub allow_alo_slide: bool,
    pub ref_basis_skew_weight: f64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct InventoryConfig {
    pub hard_cap_usd: f64,
    pub soft_cap_ratio: f64,
    pub base_skew_bps_at_full: f64,
    pub long_aging_start_secs: u64,
    pub long_aging_skew_bps_per_min: f64,
    pub long_aging_max_extra_skew_bps: f64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RiskConfig {
    pub hourly_loss_limit_usd: f64,
    pub daily_loss_limit_usd: f64,
    pub ws_stale_timeout_ms: u64,
    pub vol_jump_window_ms: u64,
    pub vol_jump_halt_bps: f64,
    pub vol_jump_cooldown_secs: u64,
    pub ref_basis_ema_secs: f64,
    pub ref_basis_dev_halt_bps: f64,
    pub quote_actions_per_sec: f64,
    pub quote_burst: f64,
    pub cancel_reserve_actions_per_sec: f64,
    pub cancel_reserve_burst: f64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TelemetryConfig {
    pub ledger_dir: String,
    pub est_maker_rebate_bps: f64,
}

/// 严禁实现 Deserialize 或直接打印私钥
#[derive(Clone)]
pub struct Credentials {
    /// 主交易账户公钥（base58），Account Stream 与 fullAccount 查询均用它
    pub account_pubkey: String,
    /// Agent Wallet（或主账户）Ed25519 私钥（base58）
    pub signer_secret_b58: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("account_pubkey", &self.account_pubkey)
            .field("signer_secret_b58", &"<REDACTED>")
            .finish()
    }
}

impl AppConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config file: {}", path.display()))?;
        let cfg: Self = toml::from_str(&raw).context("failed to parse TOML config")?;
        anyhow::ensure!(
            cfg.risk.quote_actions_per_sec + cfg.risk.cancel_reserve_actions_per_sec <= 4.01,
            "total write rate budget must not exceed 4.0 actions/s"
        );
        anyhow::ensure!(
            cfg.quote.levels_per_side >= 1 && cfg.quote.levels_per_side <= 2,
            "levels_per_side must be 1 or 2 for sandbox"
        );
        Ok(cfg)
    }
}

impl Credentials {
    pub fn from_env() -> Result<Self> {
        let account_pubkey = std::env::var("BULK_ACCOUNT_PUBKEY")
            .context("missing env BULK_ACCOUNT_PUBKEY")?;
        let signer_secret_b58 = std::env::var("BULK_SIGNER_SECRET_KEY")
            .context("missing env BULK_SIGNER_SECRET_KEY")?;
        Ok(Self {
            account_pubkey: account_pubkey.trim().to_string(),
            signer_secret_b58: signer_secret_b58.trim().to_string(),
        })
    }
}
