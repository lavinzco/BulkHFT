use anyhow::{bail, Context, Result};
use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, Timelike, Utc, Weekday};
use serde::Deserialize;
use std::path::Path;

fn default_hard_cap_buffer_ratio() -> f64 {
    1.15
}

fn default_flatten_extra_skew_bps() -> f64 {
    0.30
}

fn default_flatten_timeout_secs() -> u64 {
    120
}

fn default_flatten_log_interval_secs() -> u64 {
    30
}

fn default_max_plausible_notional_to_equity_ratio() -> f64 {
    5.0
}

#[derive(Debug, Clone, Deserialize)]
pub struct AppConfig {
    pub exchange: ExchangeConfig,
    pub quote: QuoteConfig,
    pub inventory: InventoryConfig,
    pub risk: RiskConfig,
    pub telemetry: TelemetryConfig,
    #[serde(default)]
    pub session: SessionConfig,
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
    #[serde(default = "default_hard_cap_buffer_ratio")]
    pub hard_cap_buffer_ratio: f64,
    pub soft_cap_ratio: f64,
    pub base_skew_bps_at_full: f64,
    #[serde(default = "default_flatten_extra_skew_bps")]
    pub flatten_extra_skew_bps: f64,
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
    #[serde(default = "default_flatten_timeout_secs")]
    pub flatten_timeout_secs: u64,
    #[serde(default = "default_flatten_log_interval_secs")]
    pub flatten_log_interval_secs: u64,
    #[serde(default = "default_max_plausible_notional_to_equity_ratio")]
    pub max_plausible_notional_to_equity_ratio: f64,
    /// 可选开仓挂单硬上限；省略时按 2 * levels_per_side + 2 推导（levels_per_side=1 时为 4）
    #[serde(default)]
    pub max_open_orders: Option<usize>,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionTimezone {
    /// 纯 UTC (+00:00)
    Utc,
    /// 固定 EST (UTC-5，不随夏令时切换)
    Est,
    /// 美东时间 America/New_York（自动按 2007+ 美国夏令时规则在 EST/EDT 间切换）
    #[default]
    #[serde(alias = "et", alias = "ny")]
    UsEastern,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeWindow {
    pub start_min: u32,
    pub end_min: u32,
}

impl TimeWindow {
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        let (start_s, end_s) = trimmed
            .split_once('-')
            .with_context(|| format!("invalid session window '{raw}', expected HH:MM-HH:MM"))?;
        let start_min = parse_hhmm(start_s, false)
            .with_context(|| format!("invalid start time in session window '{raw}'"))?;
        let end_min = parse_hhmm(end_s, true)
            .with_context(|| format!("invalid end time in session window '{raw}'"))?;
        if start_min == end_min {
            bail!("session window '{raw}' must have non-zero duration");
        }
        Ok(Self { start_min, end_min })
    }

    /// 半开区间 [start_min, end_min)，支持跨午夜（例如 22:00-02:00）
    pub fn contains(&self, minute_of_day: u32) -> bool {
        if self.start_min < self.end_min {
            minute_of_day >= self.start_min && minute_of_day < self.end_min
        } else {
            minute_of_day >= self.start_min || minute_of_day < self.end_min
        }
    }
}

fn parse_hhmm(s: &str, allow_2400: bool) -> Result<u32> {
    let (hh_s, mm_s) = s
        .trim()
        .split_once(':')
        .with_context(|| format!("expected HH:MM, got '{s}'"))?;
    let hh: u32 = hh_s.parse().with_context(|| format!("invalid hour '{hh_s}'"))?;
    let mm: u32 = mm_s.parse().with_context(|| format!("invalid minute '{mm_s}'"))?;
    if allow_2400 && hh == 24 && mm == 0 {
        return Ok(24 * 60);
    }
    if hh >= 24 || mm >= 60 {
        bail!("time '{s}' out of range");
    }
    Ok(hh * 60 + mm)
}

/// 按美国 2007+ 夏令时规则判断 UTC 时刻是否处于美东夏令时 (EDT, UTC-4)：
/// - 开始：3 月第 2 个周日 02:00 EST = 07:00 UTC
/// - 结束：11 月第 1 个周日 02:00 EDT = 06:00 UTC
fn is_us_eastern_dst(now_utc: DateTime<Utc>) -> bool {
    let year = now_utc.year();
    let mar1 = NaiveDate::from_ymd_opt(year, 3, 1).expect("valid March 1");
    let first_sun_mar = 1 + (7 - mar1.weekday().num_days_from_sunday()) % 7;
    let second_sun_mar = first_sun_mar + 7;
    let dst_start_utc = NaiveDate::from_ymd_opt(year, 3, second_sun_mar)
        .expect("valid 2nd Sunday of March")
        .and_hms_opt(7, 0, 0)
        .expect("valid time")
        .and_utc();

    let nov1 = NaiveDate::from_ymd_opt(year, 11, 1).expect("valid Nov 1");
    let first_sun_nov = 1 + (7 - nov1.weekday().num_days_from_sunday()) % 7;
    let dst_end_utc = NaiveDate::from_ymd_opt(year, 11, first_sun_nov)
        .expect("valid 1st Sunday of Nov")
        .and_hms_opt(6, 0, 0)
        .expect("valid time")
        .and_utc();

    now_utc >= dst_start_utc && now_utc < dst_end_utc
}

#[derive(Debug, Clone, Deserialize)]
pub struct SessionConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub timezone: SessionTimezone,
    #[serde(default)]
    pub allow_weekends: bool,
    #[serde(default)]
    pub allowed_windows: Vec<String>,
    #[serde(default)]
    pub blocked_windows: Vec<String>,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            timezone: SessionTimezone::UsEastern,
            allow_weekends: false,
            allowed_windows: Vec::new(),
            blocked_windows: Vec::new(),
        }
    }
}

impl SessionConfig {
    pub fn validate(&self) -> Result<()> {
        for raw in &self.allowed_windows {
            TimeWindow::parse(raw)?;
        }
        for raw in &self.blocked_windows {
            TimeWindow::parse(raw)?;
        }
        Ok(())
    }

    pub fn to_local(&self, now_utc: DateTime<Utc>) -> DateTime<FixedOffset> {
        let offset = match self.timezone {
            SessionTimezone::Utc => FixedOffset::east_opt(0).expect("UTC offset"),
            SessionTimezone::Est => FixedOffset::west_opt(5 * 3600).expect("EST offset"),
            SessionTimezone::UsEastern => {
                if is_us_eastern_dst(now_utc) {
                    FixedOffset::west_opt(4 * 3600).expect("EDT offset")
                } else {
                    FixedOffset::west_opt(5 * 3600).expect("EST offset")
                }
            }
        };
        now_utc.with_timezone(&offset)
    }

    /// 返回当前时刻是否允许双边开新仓报价；窗口外仍允许 reduce_only 减仓。
    pub fn is_open_at(&self, now_utc: DateTime<Utc>) -> bool {
        if !self.enabled {
            return true;
        }
        let local = self.to_local(now_utc);
        if !self.allow_weekends && matches!(local.weekday(), Weekday::Sat | Weekday::Sun) {
            return false;
        }
        let minute_of_day = local.hour() * 60 + local.minute();

        for raw in &self.blocked_windows {
            if let Ok(w) = TimeWindow::parse(raw) {
                if w.contains(minute_of_day) {
                    return false;
                }
            }
        }

        if self.allowed_windows.is_empty() {
            return true;
        }

        self.allowed_windows
            .iter()
            .filter_map(|raw| TimeWindow::parse(raw).ok())
            .any(|w| w.contains(minute_of_day))
    }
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
    /// 挂单数硬上限：默认 2 * levels_per_side + 2（levels_per_side = 1 时为 4）
    pub fn effective_max_open_orders(&self) -> usize {
        self.risk
            .max_open_orders
            .unwrap_or(2 * self.quote.levels_per_side + 2)
    }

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
        anyhow::ensure!(
            cfg.inventory.hard_cap_usd > 0.0 && cfg.inventory.hard_cap_buffer_ratio >= 1.0,
            "hard_cap_usd must be > 0 and hard_cap_buffer_ratio >= 1.0"
        );
        anyhow::ensure!(
            cfg.inventory.soft_cap_ratio > 0.0 && cfg.inventory.soft_cap_ratio < 1.0,
            "soft_cap_ratio must be in (0, 1)"
        );
        anyhow::ensure!(
            cfg.risk.flatten_timeout_secs >= 10 && cfg.risk.flatten_log_interval_secs >= 1,
            "flatten_timeout_secs must be >= 10 and flatten_log_interval_secs >= 1"
        );
        anyhow::ensure!(
            cfg.risk.max_plausible_notional_to_equity_ratio > 0.0,
            "max_plausible_notional_to_equity_ratio must be > 0"
        );
        if let Some(cap) = cfg.risk.max_open_orders {
            anyhow::ensure!(
                cap >= 2 * cfg.quote.levels_per_side,
                "max_open_orders must be >= 2 * levels_per_side"
            );
        }
        cfg.session.validate()?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(y: i32, m: u32, d: u32, hh: u32, mm: u32) -> DateTime<Utc> {
        NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_opt(hh, mm, 0)
            .unwrap()
            .and_utc()
    }

    #[test]
    fn effective_max_open_orders_derives_from_levels_per_side() {
        let raw = include_str!("../config.example.toml");
        let cfg: AppConfig = toml::from_str(raw).unwrap();
        assert_eq!(cfg.quote.levels_per_side, 1);
        assert_eq!(cfg.effective_max_open_orders(), 4);
        assert!(!cfg.session.enabled);
        cfg.session.validate().unwrap();

        let mut cfg2 = cfg.clone();
        cfg2.quote.levels_per_side = 2;
        assert_eq!(cfg2.effective_max_open_orders(), 6);

        cfg2.risk.max_open_orders = Some(8);
        assert_eq!(cfg2.effective_max_open_orders(), 8);
    }

    #[test]
    fn session_gate_disabled_always_open_and_backward_compatible() {
        let cfg = SessionConfig::default();
        assert!(!cfg.enabled);
        // 周六任意时刻：关闭门控时仍开放
        assert!(cfg.is_open_at(utc(2026, 12, 5, 14, 0)));
    }

    #[test]
    fn session_gate_us_eastern_handles_winter_est_dst_and_weekends() {
        let cfg = SessionConfig {
            enabled: true,
            timezone: SessionTimezone::UsEastern,
            allow_weekends: false,
            allowed_windows: vec!["09:30-15:00".into()],
            blocked_windows: vec!["15:00-16:00".into()],
        };
        cfg.validate().unwrap();

        // 2026-12-04 周五（冬令时 EST=UTC-5）：14:30 UTC = 09:30 EST -> 开；19:59 UTC = 14:59 EST -> 开
        assert!(!cfg.is_open_at(utc(2026, 12, 4, 14, 29)));
        assert!(cfg.is_open_at(utc(2026, 12, 4, 14, 30)));
        assert!(cfg.is_open_at(utc(2026, 12, 4, 19, 59)));
        // 20:00 UTC = 15:00 EST（尾盘禁用时段）-> 关
        assert!(!cfg.is_open_at(utc(2026, 12, 4, 20, 0)));
        // 2026-12-05 周六 15:00 UTC = 10:00 EST（周末）-> 关
        assert!(!cfg.is_open_at(utc(2026, 12, 5, 15, 0)));

        // 2026-07-06 周一（夏令时 EDT=UTC-4）：13:30 UTC = 09:30 EDT -> 开；19:00 UTC = 15:00 EDT -> 关
        assert!(!cfg.is_open_at(utc(2026, 7, 6, 13, 29)));
        assert!(cfg.is_open_at(utc(2026, 7, 6, 13, 30)));
        assert!(cfg.is_open_at(utc(2026, 7, 6, 18, 59)));
        assert!(!cfg.is_open_at(utc(2026, 7, 6, 19, 0)));
    }

    #[test]
    fn session_gate_utc_and_fixed_est_and_midnight_wrap() {
        let utc_cfg = SessionConfig {
            enabled: true,
            timezone: SessionTimezone::Utc,
            allow_weekends: true,
            allowed_windows: vec!["22:00-02:00".into()],
            blocked_windows: vec!["23:30-00:00".into()],
        };
        assert!(utc_cfg.is_open_at(utc(2026, 12, 5, 22, 30)));
        assert!(!utc_cfg.is_open_at(utc(2026, 12, 5, 23, 45))); // blocked takes precedence
        assert!(utc_cfg.is_open_at(utc(2026, 12, 6, 1, 59)));
        assert!(!utc_cfg.is_open_at(utc(2026, 12, 6, 2, 0)));

        // 固定 EST (UTC-5) 在夏季不偏移到 UTC-4
        let fixed_est = SessionConfig {
            enabled: true,
            timezone: SessionTimezone::Est,
            allow_weekends: false,
            allowed_windows: vec!["09:30-15:00".into()],
            blocked_windows: vec![],
        };
        assert!(!fixed_est.is_open_at(utc(2026, 7, 6, 14, 0))); // 09:00 fixed EST
        assert!(fixed_est.is_open_at(utc(2026, 7, 6, 14, 30))); // 09:30 fixed EST
    }

    #[test]
    fn invalid_session_window_fails_validation() {
        let bad = SessionConfig {
            enabled: true,
            allowed_windows: vec!["25:00-26:00".into()],
            ..Default::default()
        };
        assert!(bad.validate().is_err());
    }
}
