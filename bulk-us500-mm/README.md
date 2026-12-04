# bulk-us500-mm

BULK `US500-USD` 300–500 USDC 沙盒被动做市实盘 Rust 引擎（面向 AWS 东京 `ap-northeast-1`）。

## 模块结构

- `src/config.rs`：TOML 策略/风控配置与环境变量密钥隔离（私钥禁止落盘与打印）。
- `src/protocol/types.rs`：BULK 公开行情与私有协议强类型定义（覆盖 `oid` vs `orderId` 命名差、带符号数量 `SignedQty`、HTTP 200 错误态、`fullAccount` 数组外壳）。
- `src/marketdata/orderbook.rs`：带幽灵挂单自愈机制的 `BTreeMap` 订单簿、本地心跳超时监测与短时跳价统计。
- `src/marketdata/hl_ref.rs`：只读 Hyperliquid `xyz:SP500` BBO 慢参考源与 60s 时间加权 EMA 基差残差计算（仅作慢基差/异常熔断，不作快撤单源）。
- `src/strategy/quote_engine.rs`：纯函数无副作用报价器（点差门控、70% 软上限单边暂停、多头持仓老化衰减、按边独立死区、强校验永不交叉）。
- `src/risk/guard.rs`：独立风控守卫（小时/日亏硬熔断、WS 心跳超时、簿交叉、短时跳价、慢基差偏离、重连对账门控）。
- `src/execution/signer.rs`：`bulk-keychain` 主网签名域适配器（显式 `i=false` 全仓，支持 Agent Wallet 单批次原子下撤单与紧急 `cxa`）。
- `src/execution/bulk_exec.rs`：动态拉取 `/exchangeInfo`、双轨限频令牌桶（报价桶 <= 3/s + 撤单专享桶 1/s）、`POST /account` (`fullAccount`) 对账与独立 REST `cxa` 逃生舱。
- `src/telemetry/ledger.rs`：JSONL 双账本（纯交易 PnL + 1s/5s/30s Markout 与预估返佣彻底拆分）、`tradeId` 幂等去重、RTT 分位数统计。
- `src/probe.rs`：`--probe-once` 零成交风险主网小单实测探针（`-50 bps` 挂 `$55` ALO 单 → 抓完整 JSON 回执 → 撤单复核）。

## 快速开始

```bash
cp config.example.toml config.toml
export BULK_ACCOUNT_PUBKEY="<主账户base58公钥>"
export BULK_SIGNER_SECRET_KEY="<Agent Wallet base58私钥>"

# 1. 编译检查 & 单元测试（含自愈订单簿、报价器与带符号数量解析测试）
cargo test

# 2. 首次上实盘前先跑 --probe-once（在 best_bid - 50 bps 挂一笔 $55 ALO 单并立即全撤）
cargo run --release -- --config config.toml --probe-once

# 3. 核验日志无误后启动沙盒实盘
cargo run --release -- --config config.toml
```

> 注：`bulk-keychain` 固定为 `=0.1.34`；出站按主网 v11 信封签名（`actions||nonce_le||account||domain`，限价单去掉 SDK 多写的 commission 字节），不要改回 `sign` / `sign_group`。
