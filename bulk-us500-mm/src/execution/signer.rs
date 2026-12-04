use crate::config::Credentials;
use crate::strategy::quote_engine::DesiredQuote;
use anyhow::{bail, ensure, Context, Result};
use bulk_keychain::{prepare_action, Action, Hash, Keypair, Pubkey, SignatureDomain, Signer};
use serde_json::{json, Value};

/// 封装 bulk-keychain 签名接口，隔离底层 SDK 版本细节。
/// 对齐 crates.io `bulk-keychain` 0.1.34，并按当前主网 v11 验签布局出站。
pub struct BulkSigner {
    account_pubkey: String,
    signer_secret_b58: String,
}

fn units_to_dec(units: u64) -> String {
    let whole = units / 100_000_000;
    let frac = units % 100_000_000;
    if frac == 0 {
        whole.to_string()
    } else {
        format!("{whole}.{frac:08}")
            .trim_end_matches('0')
            .to_string()
    }
}

fn rewrite_scaled_fields(v: &mut Value) {
    match v {
        Value::Object(map) => {
            for key in ["px", "sz"] {
                if let Some(Value::Number(n)) = map.get(key) {
                    if let Some(f) = n.as_f64() {
                        let units = (f * 1e8).round() as u64;
                        map.insert(key.to_string(), Value::String(units_to_dec(units)));
                    }
                }
            }
            for child in map.values_mut() {
                rewrite_scaled_fields(child);
            }
        }
        Value::Array(arr) => arr.iter_mut().for_each(rewrite_scaled_fields),
        _ => {}
    }
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u64).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

fn scaled_units(v: &Value) -> Result<u64> {
    let f = match v {
        Value::Number(n) => n.as_f64().context("px/sz is not a finite number")?,
        Value::String(s) => s.parse::<f64>().context("px/sz decimal string")?,
        _ => bail!("px/sz must be a number or decimal string"),
    };
    let units = (f * 1e8).round();
    ensure!(
        units >= 1.0 && units < u64::MAX as f64,
        "px/sz out of fixed-point range"
    );
    Ok(units as u64)
}

fn tif_tag(v: &Value) -> Result<u32> {
    match v.as_str().unwrap_or("") {
        "GTC" => Ok(0),
        "IOC" => Ok(1),
        "ALO" => Ok(2),
        "ALO_SLIDE" => Ok(3),
        "ALO_JOIN" => Ok(4),
        other => bail!("unsupported tif {other}"),
    }
}

/// 按主网当前 v11 布局编码 actions（不带 version 前缀，限价单不含
/// 0.1.34 多写的 trailing `commission: Option::None`）。
fn encode_v11_actions(actions: &[Value]) -> Result<Vec<u8>> {
    ensure!(!actions.is_empty(), "empty actions");
    let mut out = Vec::new();
    out.extend_from_slice(&(actions.len() as u64).to_le_bytes());
    for action in actions {
        if let Some(limit) = action.get("l") {
            if limit.get("builderCode").is_some() {
                bail!("builderCode signing is not aligned on this local patch");
            }
            out.extend_from_slice(&1u32.to_le_bytes());
            put_str(&mut out, limit.get("c").and_then(Value::as_str).context("limit c")?);
            out.push(u8::from(
                limit.get("b").and_then(Value::as_bool).context("limit b")?,
            ));
            out.extend_from_slice(
                &scaled_units(limit.get("px").context("limit px")?)?.to_le_bytes(),
            );
            out.extend_from_slice(
                &scaled_units(limit.get("sz").context("limit sz")?)?.to_le_bytes(),
            );
            out.extend_from_slice(&tif_tag(limit.get("tif").context("limit tif")?)?.to_le_bytes());
            out.push(u8::from(
                limit.get("r").and_then(Value::as_bool).unwrap_or(false),
            ));
            out.push(u8::from(
                limit.get("i").and_then(Value::as_bool).unwrap_or(false),
            ));
        } else if let Some(cx) = action.get("cx") {
            out.extend_from_slice(&3u32.to_le_bytes());
            put_str(&mut out, cx.get("c").and_then(Value::as_str).context("cx c")?);
            let oid = Hash::from_base58(cx.get("oid").and_then(Value::as_str).context("cx oid")?)?;
            out.extend_from_slice(oid.as_bytes());
        } else if let Some(cxa) = action.get("cxa") {
            out.extend_from_slice(&4u32.to_le_bytes());
            let symbols = cxa
                .get("c")
                .and_then(Value::as_array)
                .context("cxa c")?;
            out.extend_from_slice(&(symbols.len() as u64).to_le_bytes());
            for symbol in symbols {
                put_str(
                    &mut out,
                    symbol.as_str().context("cxa symbol")?,
                );
            }
        } else {
            bail!("unsupported action for mainnet v11 encoder: {action}");
        }
    }
    Ok(out)
}

fn sign_action_for_mainnet(
    signer: &mut Signer,
    action: &Action,
    nonce: u64,
    account: &Pubkey,
) -> Result<Value> {
    let prepared = prepare_action(
        action,
        signer.signature_domain(),
        account,
        Some(&signer.pubkey()),
        Some(nonce),
    )?;
    let mut actions = Value::Array(prepared.actions);
    rewrite_scaled_fields(&mut actions);
    let action_list = actions
        .as_array()
        .context("prepared actions must be an array")?;
    let mut message = encode_v11_actions(action_list)?;
    message.extend_from_slice(&nonce.to_le_bytes());
    message.extend_from_slice(account.as_bytes());
    message.push(signer.signature_domain() as u8);
    let signature = signer.sign_bytes(&message);
    Ok(json!({
        "actions": actions,
        "nonce": nonce.to_string(),
        "account": prepared.account,
        "signer": prepared.signer,
        "signature": signature,
    }))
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

    fn signer_and_account(&self) -> Result<(Signer, Pubkey)> {
        let keypair = Keypair::from_base58(&self.signer_secret_b58)?;
        let account = Pubkey::from_base58(&self.account_pubkey)?;
        Ok((Signer::new(keypair, SignatureDomain::Mainnet), account))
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
        use bulk_keychain::{Cancel, Order, OrderItem, TimeInForce};

        let (mut signer, account) = self.signer_and_account()?;

        let mut items: Vec<OrderItem> = Vec::with_capacity(cancel_oids.len() + quotes.len());

        // 1. 撤单排在最前；0.1.34 的 Cancel::new 需要 Hash（base58 oid）
        for oid in cancel_oids {
            items.push(Cancel::new(symbol, Hash::from_base58(oid)?).into());
        }

        // 2. ALO 限价单紧随其后（默认 iso=false 全仓，不调用 isolated()）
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

        // 不用 sign_group：它走 sign_action_self，会把 account 写成 signer 公钥。
        // 这里保持 Agent Wallet 代主账户签名：显式传入主账户公钥。
        let nonce = bulk_keychain::nonce::current_timestamp_nanos();
        let action = Action::Order { orders: items };
        sign_action_for_mainnet(&mut signer, &action, nonce, &account)
    }

    /// 紧急全撤（cxa），供风控熔断、WS 断流、SIGINT/SIGTERM 与 panic hook 调用
    pub fn sign_cancel_all(&self, symbol: &str) -> Result<Value> {
        use bulk_keychain::{CancelAll, OrderItem};

        let (mut signer, account) = self.signer_and_account()?;
        let item: OrderItem = CancelAll::for_symbols(vec![symbol.to_string()]).into();
        let nonce = bulk_keychain::nonce::current_timestamp_nanos();
        let action = Action::Order { orders: vec![item] };
        sign_action_for_mainnet(&mut signer, &action, nonce, &account)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bulk_keychain::{Cancel, CancelAll, Order, OrderItem, TimeInForce};

    const V12: [u8; 4] = [0x0c, 0x00, 0x00, 0x00];

    fn dummy_account() -> Pubkey {
        Pubkey::from_bytes([7u8; 32])
    }

    fn sdk_v11_suffix(action: &Action, nonce: u64) -> Vec<u8> {
        let prepared = prepare_action(
            action,
            SignatureDomain::Mainnet,
            &dummy_account(),
            None,
            Some(nonce),
        )
        .unwrap();
        assert_eq!(&prepared.message_bytes[..4], &V12);
        prepared.message_bytes[4..].to_vec()
    }

    fn json_v11_message(actions: &[Value], nonce: u64) -> Vec<u8> {
        let mut message = encode_v11_actions(actions).unwrap();
        message.extend_from_slice(&nonce.to_le_bytes());
        message.extend_from_slice(dummy_account().as_bytes());
        message.push(SignatureDomain::Mainnet as u8);
        message
    }

    fn strip_one_trailing_option(sdk_v11: &[u8]) -> Vec<u8> {
        let mut out = sdk_v11[..sdk_v11.len() - 42].to_vec();
        out.extend_from_slice(&sdk_v11[sdk_v11.len() - 41..]);
        out
    }

    #[test]
    fn v11_cancel_all_matches_sdk() {
        let item: OrderItem = CancelAll::for_symbols(vec!["US500-USD".to_string()]).into();
        let action = Action::Order {
            orders: vec![item],
        };
        let nonce = 42u64;
        let prepared = prepare_action(
            &action,
            SignatureDomain::Mainnet,
            &dummy_account(),
            None,
            Some(nonce),
        )
        .unwrap();
        assert_eq!(
            json_v11_message(&prepared.actions, nonce),
            sdk_v11_suffix(&action, nonce)
        );
    }

    #[test]
    fn v11_cancel_matches_sdk() {
        let oid = Hash::from_bytes([9u8; 32]);
        let action = Action::Order {
            orders: vec![Cancel::new("US500-USD", oid).into()],
        };
        let nonce = 42u64;
        let prepared = prepare_action(
            &action,
            SignatureDomain::Mainnet,
            &dummy_account(),
            None,
            Some(nonce),
        )
        .unwrap();
        assert_eq!(
            json_v11_message(&prepared.actions, nonce),
            sdk_v11_suffix(&action, nonce)
        );
    }

    #[test]
    fn v11_limit_drops_sdk_commission_byte() {
        let order = Order::limit("US500-USD", true, 7309.831, 0.00752412, TimeInForce::Alo);
        let action = Action::Order {
            orders: vec![order.into()],
        };
        let nonce = 42u64;
        let prepared = prepare_action(
            &action,
            SignatureDomain::Mainnet,
            &dummy_account(),
            None,
            Some(nonce),
        )
        .unwrap();
        let mut actions = prepared.actions.clone();
        for action in &mut actions {
            rewrite_scaled_fields(action);
        }
        let ours = json_v11_message(&actions, nonce);
        let sdk = sdk_v11_suffix(&action, nonce);
        assert_eq!(ours.len() + 1, sdk.len());
        assert_eq!(ours, strip_one_trailing_option(&sdk));
    }

    #[test]
    fn v11_cancel_plus_limit_strips_only_limit_option() {
        let oid = Hash::from_bytes([9u8; 32]);
        let order = Order::limit("US500-USD", true, 7309.831, 0.00752412, TimeInForce::Alo);
        let action = Action::Order {
            orders: vec![Cancel::new("US500-USD", oid).into(), order.into()],
        };
        let nonce = 99u64;
        let prepared = prepare_action(
            &action,
            SignatureDomain::Mainnet,
            &dummy_account(),
            None,
            Some(nonce),
        )
        .unwrap();
        let mut actions = prepared.actions.clone();
        for item in &mut actions {
            rewrite_scaled_fields(item);
        }
        let ours = json_v11_message(&actions, nonce);
        let sdk = sdk_v11_suffix(&action, nonce);
        assert_eq!(actions.len(), 2);
        assert_eq!(ours.len() + 1, sdk.len());
        assert_eq!(ours, strip_one_trailing_option(&sdk));
    }

    #[test]
    fn v11_two_limits_strips_two_option_bytes() {
        let a = Order::limit("US500-USD", true, 7309.831, 0.00752412, TimeInForce::Alo);
        let b = Order::limit("US500-USD", false, 7315.0, 0.00752, TimeInForce::Alo);
        let action = Action::Order {
            orders: vec![a.into(), b.into()],
        };
        let nonce = 7u64;
        let prepared = prepare_action(
            &action,
            SignatureDomain::Mainnet,
            &dummy_account(),
            None,
            Some(nonce),
        )
        .unwrap();
        let mut actions = prepared.actions.clone();
        for item in &mut actions {
            rewrite_scaled_fields(item);
        }
        let ours = json_v11_message(&actions, nonce);
        let sdk = sdk_v11_suffix(&action, nonce);
        assert_eq!(ours.len() + 2, sdk.len());
        // 两个多余字节分别嵌在两笔限价单末尾，不能只剥最后一字节。
        assert_ne!(ours, strip_one_trailing_option(&sdk));
    }
}
