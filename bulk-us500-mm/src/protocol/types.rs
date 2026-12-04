use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 统一封装带符号数量，防止将 BULK 卖单负数量误当无符号剩余量做加减
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SignedQty(pub f64);

impl SignedQty {
    pub fn abs(self) -> f64 {
        self.0.abs()
    }
    pub fn is_sell(self) -> bool {
        self.0 < 0.0
    }
    pub fn is_buy(self) -> bool {
        self.0 > 0.0
    }
    pub fn raw(self) -> f64 {
        self.0
    }
}

/// 启动时从 /api/v1/exchangeInfo 动态拉取，严禁硬编码
#[derive(Debug, Clone, Copy)]
pub struct MarketRules {
    pub tick_size: f64,
    pub step_size: f64,
    pub min_notional: f64,
}

impl MarketRules {
    pub fn round_bid_px(&self, px: f64) -> f64 {
        ((px / self.tick_size).floor()) * self.tick_size
    }
    pub fn round_ask_px(&self, px: f64) -> f64 {
        ((px / self.tick_size).ceil()) * self.tick_size
    }
    pub fn round_size_up(&self, sz: f64) -> f64 {
        ((sz / self.step_size).ceil()) * self.step_size
    }
    pub fn round_size_down(&self, sz: f64) -> f64 {
        ((sz / self.step_size).floor()) * self.step_size
    }
}

// ============================================================
// 1. 公开行情 WS 类型（兼容 {px, sz, n} 与 [px, sz]）
// ============================================================

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum RawBookLevel {
    Obj {
        px: f64,
        sz: f64,
        #[serde(default)]
        n: Option<u64>,
    },
    Arr(f64, f64),
}

impl RawBookLevel {
    pub fn px_sz(&self) -> (f64, f64) {
        match *self {
            RawBookLevel::Obj { px, sz, .. } => (px, sz),
            RawBookLevel::Arr(px, sz) => (px, sz),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct BookPayload {
    pub symbol: Option<String>,
    /// 19 位纳秒时间戳
    pub timestamp: u64,
    /// [bids, asks]
    pub levels: [Vec<RawBookLevel>; 2],
}

#[derive(Debug, Clone, Deserialize)]
pub struct PublicTrade {
    pub px: f64,
    pub sz: f64,
    /// 官方布尔极性未 100% 核实，禁止硬编码方向假设，原样记录供实盘核验
    pub side: bool,
    /// 13 位毫秒时间戳 -> 内部统一乘 1_000_000 转纳秒
    pub time: u64,
}

impl PublicTrade {
    pub fn time_ns(&self) -> u64 {
        if self.time < 10_000_000_000_000 {
            self.time.saturating_mul(1_000_000)
        } else {
            self.time
        }
    }
}

// ============================================================
// 2. POST /api/v1/order 响应（OrderResponse）
// ============================================================

#[derive(Debug, Clone, Deserialize)]
pub struct OrderResponse {
    /// "ok" | "error"（注意：鉴权失败也会走 HTTP 200 且 status == "error"）
    pub status: String,
    #[serde(default)]
    pub response: Option<OrderResponseBody>,
    #[serde(default)]
    pub error: Option<Value>,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OrderResponseBody {
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub data: OrderResponseData,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OrderResponseData {
    #[serde(default)]
    pub statuses: Vec<Value>,
}

/// 从 statuses 数组中每个外部标记单键对象解析出的强类型状态
#[derive(Debug, Clone)]
pub enum OrderActionStatus {
    Working {
        oid: String,
        filled_sz: SignedQty,
        remaining_sz: SignedQty,
        vwap: Option<f64>,
    },
    Filled {
        oid: String,
        total_sz: SignedQty,
        avg_px: f64,
    },
    PartiallyFilled {
        oid: String,
        filled_sz: Option<SignedQty>,
        remaining_sz: Option<SignedQty>,
        avg_px: Option<f64>,
    },
    RejectedCrossing {
        oid: String,
    },
    RejectedDuplicate {
        oid: String,
    },
    RejectedRiskLimit {
        oid: String,
        reason: Option<String>,
    },
    RejectedInvalid {
        oid: String,
        reason: Option<String>,
    },
    Error {
        message: String,
    },
    Other {
        tag: String,
        raw: Value,
    },
}

impl OrderActionStatus {
    pub fn parse_value(v: &Value) -> Self {
        let Some(map) = v.as_object() else {
            return Self::Other {
                tag: "non_object".into(),
                raw: v.clone(),
            };
        };
        let Some((tag, body)) = map.iter().next() else {
            return Self::Other {
                tag: "empty".into(),
                raw: v.clone(),
            };
        };
        let s = |k: &str| body.get(k).and_then(Value::as_str).map(str::to_string);
        let f = |k: &str| body.get(k).and_then(Value::as_f64);

        match tag.as_str() {
            "working" => Self::Working {
                oid: s("oid").unwrap_or_default(),
                filled_sz: SignedQty(f("filledSz").unwrap_or(0.0)),
                remaining_sz: SignedQty(f("remainingSz").unwrap_or(0.0)),
                vwap: f("vwap"),
            },
            "filled" => Self::Filled {
                oid: s("oid").unwrap_or_default(),
                total_sz: SignedQty(f("totalSz").unwrap_or(0.0)),
                avg_px: f("avgPx").unwrap_or(0.0),
            },
            "partiallyFilled" => Self::PartiallyFilled {
                oid: s("oid").unwrap_or_default(),
                filled_sz: f("filledSz").or_else(|| f("totalSz")).map(SignedQty),
                remaining_sz: f("remainingSz").map(SignedQty),
                avg_px: f("avgPx").or_else(|| f("vwap")),
            },
            "rejectedCrossing" => Self::RejectedCrossing {
                oid: s("oid").unwrap_or_default(),
            },
            "rejectedDuplicate" => Self::RejectedDuplicate {
                oid: s("oid").unwrap_or_default(),
            },
            "rejectedRiskLimit" => Self::RejectedRiskLimit {
                oid: s("oid").unwrap_or_default(),
                reason: s("reason"),
            },
            "rejectedInvalid" => Self::RejectedInvalid {
                oid: s("oid").unwrap_or_default(),
                reason: s("reason"),
            },
            "error" => Self::Error {
                message: s("message").unwrap_or_else(|| body.to_string()),
            },
            other => Self::Other {
                tag: other.to_string(),
                raw: body.clone(),
            },
        }
    }
}

// ============================================================
// 3. Account Stream WS 事件（orderUpdate 短字段 + fill 全称字段）
// ============================================================

#[derive(Debug, Clone, Deserialize)]
pub struct WsOrderUpdate {
    pub ot: Option<String>,
    /// 字符串形式：working / filled / partiallyFilled / rejectedCrossing / cancelled 等
    pub status: String,
    pub sym: String,
    /// 注意：WS orderUpdate 用 oid
    pub oid: String,
    pub px: f64,
    /// 带符号（负=卖）
    #[serde(rename = "origSz")]
    pub orig_sz: SignedQty,
    /// 带符号剩余量（负=卖）
    pub sz: SignedQty,
    /// 非负累计成交量
    #[serde(rename = "fillSz")]
    pub fill_sz: f64,
    #[serde(default)]
    pub vwap: Option<f64>,
    #[serde(default)]
    pub tif: Option<String>,
    #[serde(default)]
    pub r: Option<bool>,
    #[serde(default)]
    pub mk: Option<bool>,
    #[serde(default)]
    pub trigger: Option<Value>,
    #[serde(default)]
    pub ts: Option<u64>,
    #[serde(default)]
    pub iso: Option<bool>,
    #[serde(default)]
    pub reason: Option<String>,
}

impl WsOrderUpdate {
    pub fn is_terminal(&self) -> bool {
        !matches!(self.status.as_str(), "working" | "open" | "accepted")
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WsFill {
    /// 形如 "34554078:127"（slot:sequence），用作双账本幂等去重键
    pub trade_id: String,
    pub symbol: String,
    /// 注意：WS fill 用 orderId（不是 oid）
    pub order_id: String,
    pub price: f64,
    pub size: f64,
    pub fee: f64,
    pub is_buy: bool,
    #[serde(default)]
    pub reason_code: Option<String>,
    #[serde(default)]
    pub counterparty_hint: Option<String>,
    pub timestamp: u64,
    pub maker: bool,
    /// 文档未保证必现，必须 Option 兼容
    #[serde(default)]
    pub iso: Option<bool>,
    #[serde(default)]
    pub iso_pubkey: Option<String>,
}

// ============================================================
// 4. POST /api/v1/account (type: "fullAccount") 与 WS accountSnapshot
// ============================================================

#[derive(Debug, Clone, Deserialize)]
pub struct FullAccountEnvelope {
    #[serde(rename = "fullAccount")]
    pub full_account: FullAccountData,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FullAccountData {
    #[serde(default)]
    pub kind: Option<String>,
    pub margin: AccountMargin,
    #[serde(default)]
    pub positions: Vec<AccountPosition>,
    #[serde(default)]
    pub open_orders: Vec<AccountOpenOrder>,
    #[serde(default)]
    pub leverage_settings: Vec<Value>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountMargin {
    pub total_margin: f64,
    pub available_margin: f64,
    #[serde(default)]
    pub execution_impact: f64,
    /// 转出资金余额看此字段，不要用 availableMargin
    pub transferable_balance: f64,
    pub margin_used: f64,
    #[serde(default)]
    pub margin_buffer_rate: f64,
    #[serde(default)]
    pub buffered_margin: f64,
    #[serde(default)]
    pub notional: f64,
    #[serde(default)]
    pub realized_pnl: f64,
    #[serde(default)]
    pub unrealized_pnl: f64,
    #[serde(default)]
    pub fees: f64,
    #[serde(default)]
    pub funding: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountPosition {
    pub symbol: String,
    /// 正多负空
    pub size: SignedQty,
    pub price: f64,
    #[serde(default)]
    pub iso: bool,
    #[serde(default)]
    pub iso_pubkey: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountOpenOrder {
    pub symbol: String,
    /// 注意：REST openOrders 用 orderId（不是 oid）
    pub order_id: String,
    pub price: f64,
    pub original_size: SignedQty,
    pub size: SignedQty,
    #[serde(default)]
    pub filled_size: f64,
    #[serde(default)]
    pub order_type: Option<String>,
    #[serde(default)]
    pub tif: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub iso: bool,
    #[serde(default)]
    pub iso_pubkey: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_signed_working_status() {
        let raw = json!({"working": {"oid": "abc123", "filledSz": -0.05, "remainingSz": -0.05, "vwap": 7350.5}});
        match OrderActionStatus::parse_value(&raw) {
            OrderActionStatus::Working {
                oid,
                filled_sz,
                remaining_sz,
                ..
            } => {
                assert_eq!(oid, "abc123");
                assert!(filled_sz.is_sell());
                assert!((remaining_sz.abs() - 0.05).abs() < 1e-12);
            }
            other => panic!("unexpected variant: {:?}", other),
        }
    }

    #[test]
    fn parses_full_account_array_schema() {
        let raw = json!([{
            "fullAccount": {
                "kind": "MasterEOA",
                "margin": {
                    "totalMargin": 500.0,
                    "availableMargin": 490.0,
                    "transferableBalance": 485.0,
                    "marginUsed": 10.0
                },
                "positions": [],
                "openOrders": []
            }
        }]);
        let parsed: Vec<FullAccountEnvelope> = serde_json::from_value(raw).unwrap();
        assert_eq!(parsed.len(), 1);
        assert!((parsed[0].full_account.margin.transferable_balance - 485.0).abs() < 1e-9);
    }

    #[test]
    fn parses_ws_order_update_and_fill_id_fields() {
        let ou: WsOrderUpdate = serde_json::from_value(json!({
            "ot": "limit",
            "status": "working",
            "sym": "US500-USD",
            "oid": "oid_1",
            "px": 7360.0,
            "origSz": -0.01,
            "sz": -0.005,
            "fillSz": 0.005
        }))
        .unwrap();
        assert_eq!(ou.oid, "oid_1");
        assert!(ou.sz.is_sell());
        assert!((ou.fill_sz - 0.005).abs() < 1e-12);
        assert!(!ou.is_terminal());

        let fill: WsFill = serde_json::from_value(json!({
            "tradeId": "34554078:127",
            "symbol": "US500-USD",
            "orderId": "oid_1",
            "price": 7360.0,
            "size": 0.005,
            "fee": 0.0,
            "isBuy": false,
            "timestamp": 1764840000000_u64,
            "maker": true
        }))
        .unwrap();
        assert_eq!(fill.order_id, "oid_1");
        assert!(fill.iso.is_none());
    }
}
