use crate::config::Credentials;
use crate::strategy::quote_engine::DesiredQuote;
use anyhow::Result;
use serde_json::Value;

/// 封装 bulk-keychain 签名接口，隔离底层 SDK 版本细节。
/// 首次 `cargo check` 时若方法名随小版本微调，只需对齐此文件内约 30 行即可。
pub struct BulkSigner {
    account_pubkey: String,
    signer_secret_b58: String,
}

impl BulkSigner {
    pub fn new(creds: &Credentials) -> Result<Self> {
        Ok(Self {
            account_pubkey: creds.account_pubkey.clone(),
            signer_secret_b58: creds.signer_secret_b58.clone(),
        })
    }

    pub fn account_pubkey(&self) -> &str {
        &self.account_pubkey
    }

    /// 打包单批次原子动作：先撤单 (cx) -> 再挂严格 Post-Only (ALO / ALO_SLIDE)
    /// 对应 BULK 同批次撮合优先级（先撤 -> 再 ALO -> 后普通单），仅占 1 次 RTT 与 1 次签名
    pub fn sign_batch_cancel_and_quote(
        &self,
        symbol: &str,
        cancel_oids: &[String],
        quotes: &[DesiredQuote],
        allow_alo_slide: bool,
    ) -> Result<Value> {
        use bulk_keychain::{
            Cancel, Keypair, Order, OrderItem, Pubkey, SignatureDomain, Signer, TimeInForce,
        };

        let keypair = Keypair::from_base58(&self.signer_secret_b58)?;
        let account = Pubkey::from_base58(&self.account_pubkey)?;
        let mut signer = Signer::new(keypair, SignatureDomain::Mainnet);

        let mut items: Vec<OrderItem> = Vec::with_capacity(cancel_oids.len() + quotes.len());

        // 1. 撤单排在最前
        for oid in cancel_oids {
            items.push(Cancel::new(symbol, oid).into());
        }

        // 2. ALO 限价单紧随其后（显式 i = false 全仓，参与规范二进制签名）
        let tif = if allow_alo_slide {
            TimeInForce::AloSlide
        } else {
            TimeInForce::Alo
        };
        for q in quotes {
            let order = Order::limit(symbol, q.is_buy, q.price, q.size, tif)
                .reduce_only(q.reduce_only)
                .isolated(false);
            items.push(order.into());
        }

        let signed_tx = signer.sign_group_for_account(items, account, None)?;
        Ok(serde_json::to_value(signed_tx)?)
    }

    /// 紧急全撤（cxa），供风控熔断、WS 断流、SIGINT/SIGTERM 与 panic hook 调用
    pub fn sign_cancel_all(&self, symbol: &str) -> Result<Value> {
        use bulk_keychain::{CancelAll, Keypair, OrderItem, Pubkey, SignatureDomain, Signer};

        let keypair = Keypair::from_base58(&self.signer_secret_b58)?;
        let account = Pubkey::from_base58(&self.account_pubkey)?;
        let mut signer = Signer::new(keypair, SignatureDomain::Mainnet);

        let item: OrderItem = CancelAll::new(vec![symbol.to_string()]).into();
        let signed_tx = signer.sign_for_account(item, account, None)?;
        Ok(serde_json::to_value(signed_tx)?)
    }
}
