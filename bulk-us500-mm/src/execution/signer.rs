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
            Action, Cancel, Hash, Keypair, Order, OrderItem, Pubkey, SignatureDomain, Signer,
            TimeInForce,
        };

        let keypair = Keypair::from_base58(&self.signer_secret_b58)?;
        let account = Pubkey::from_base58(&self.account_pubkey)?;
        let mut signer = Signer::new(keypair, SignatureDomain::Mainnet);

        let mut items: Vec<OrderItem> = Vec::with_capacity(cancel_oids.len() + quotes.len());

        // 1. 撤单排在最前。已发布 SDK 的 Cancel::new 接收 Hash，而不是 oid 字符串。
        for oid in cancel_oids {
            items.push(Cancel::new(symbol, Hash::from_base58(oid)?).into());
        }

        // 2. ALO 限价单紧随其后。reduce_only() 无参且只会置 true；
        // isolated() 同样只会置 true，默认已是全仓 iso=false，故不调用。
        let tif = if allow_alo_slide {
            TimeInForce::AloSlide
        } else {
            TimeInForce::Alo
        };
        for q in quotes {
            let mut order = Order::limit(symbol, q.is_buy, q.price, q.size, tif);
            if q.reduce_only {
                order = order.reduce_only();
            }
            items.push(order.into());
        }

        // 已发布 SDK 没有 sign_group_for_account。sign_group 会把 account 写成 signer 公钥，
        // 因此显式调用 sign_action，仍由主账户公钥签名。
        // 主网 v11 布局（去掉 version 前缀与 commission Option::None）不在本次改动内。
        let nonce = bulk_keychain::nonce::current_timestamp_nanos();
        let action = Action::Order { orders: items };
        let signed_tx = signer.sign_action(&action, nonce, &account)?;
        Ok(serde_json::to_value(signed_tx)?)
    }

    /// 紧急全撤（cxa），供风控熔断、WS 断流、SIGINT/SIGTERM 与 panic hook 调用
    pub fn sign_cancel_all(&self, symbol: &str) -> Result<Value> {
        use bulk_keychain::{
            Action, CancelAll, Keypair, OrderItem, Pubkey, SignatureDomain, Signer,
        };

        let keypair = Keypair::from_base58(&self.signer_secret_b58)?;
        let account = Pubkey::from_base58(&self.account_pubkey)?;
        let mut signer = Signer::new(keypair, SignatureDomain::Mainnet);

        let item: OrderItem = CancelAll::for_symbols(vec![symbol.to_string()]).into();
        let nonce = bulk_keychain::nonce::current_timestamp_nanos();
        let action = Action::Order { orders: vec![item] };
        let signed_tx = signer.sign_action(&action, nonce, &account)?;
        Ok(serde_json::to_value(signed_tx)?)
    }
}
