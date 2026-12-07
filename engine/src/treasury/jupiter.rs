//! Jupiter V6 quote & swap client preferring low-CU AMMs (e.g. ZeroFi) for WSOL -> USDC sweeps.

use serde::{Deserialize, Serialize};

pub const WSOL_MINT_STR: &str = "So11111111111111111111111111111111111111112";
pub const USDC_MINT_STR: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
pub const DEFAULT_JUPITER_V6_URL: &str = "https://api.jup.ag/swap/v1";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JupiterQuoteResponse {
    pub input_mint: String,
    pub output_mint: String,
    pub in_amount: String,
    pub out_amount: String,
    pub slippage_bps: u16,
    #[serde(default)]
    pub route_plan: Vec<serde_json::Value>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JupiterSwapResponse {
    pub swap_transaction: String,
    #[serde(default)]
    pub last_valid_block_height: u64,
}

#[derive(Clone)]
pub struct JupiterV6Client {
    base_url: String,
    preferred_dexes: Vec<String>,
    api_key: Option<String>,
    http: reqwest::Client,
}

impl JupiterV6Client {
    pub fn new(base_url: impl Into<String>, preferred_dexes: Vec<String>) -> Self {
        let api_key = std::env::var("WHAL_JUPITER_API_KEY")
            .or_else(|_| std::env::var("JUPITER_API_KEY"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            preferred_dexes,
            api_key,
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(4))
                .tcp_nodelay(true)
                .pool_idle_timeout(std::time::Duration::from_secs(90))
                .build()
                .unwrap_or_default(),
        }
    }

    fn apply_auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(ref key) = self.api_key {
            req.header("x-api-key", key)
        } else {
            req
        }
    }

    /// Builds the Jupiter V6 `/quote` URL, optionally restricting to low-CU AMMs (e.g. `ZeroFi`).
    pub fn build_quote_url(&self, amount_lamports: u64, slippage_bps: u16, use_preferred: bool) -> String {
        let mut url = format!(
            "{}/quote?inputMint={}&outputMint={}&amount={}&slippageBps={}&onlyDirectRoutes=true",
            self.base_url, WSOL_MINT_STR, USDC_MINT_STR, amount_lamports, slippage_bps
        );
        if use_preferred && !self.preferred_dexes.is_empty() {
            url.push_str("&dexes=");
            url.push_str(&self.preferred_dexes.join(","));
        }
        url
    }

    /// Fetches a WSOL -> USDC quote, preferring low-CU AMMs (ZeroFi) with automatic fallback to open routing.
    pub async fn quote_wsol_to_usdc(
        &self,
        amount_lamports: u64,
        slippage_bps: u16,
    ) -> Result<(JupiterQuoteResponse, String), reqwest::Error> {
        if !self.preferred_dexes.is_empty() {
            let preferred_url = self.build_quote_url(amount_lamports, slippage_bps, true);
            if let Ok(resp) = self.apply_auth(self.http.get(&preferred_url)).send().await {
                if let Ok(ok) = resp.error_for_status() {
                    if let Ok(quote) = ok.json::<JupiterQuoteResponse>().await {
                        let label = format!("Jupiter v6 → {}", self.preferred_dexes.join("/"));
                        return Ok((quote, label));
                    }
                }
            }
        }

        let fallback_url = self.build_quote_url(amount_lamports, slippage_bps, false);
        let quote: JupiterQuoteResponse = self
            .apply_auth(self.http.get(&fallback_url))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok((quote, "Jupiter v6 → Best Route".to_string()))
    }

    /// Fetches a general Jupiter Swap v1 quote for any input -> output mint pair (supports 2-hop BONK/USD1 & Meteora DLMM).
    pub async fn quote_swap(
        &self,
        input_mint: &str,
        output_mint: &str,
        amount: u64,
        slippage_bps: u16,
    ) -> Result<JupiterQuoteResponse, reqwest::Error> {
        let url = format!(
            "{}/quote?inputMint={}&outputMint={}&amount={}&slippageBps={}",
            self.base_url, input_mint, output_mint, amount, slippage_bps
        );
        self.apply_auth(self.http.get(&url))
            .send()
            .await?
            .error_for_status()?
            .json::<JupiterQuoteResponse>()
            .await
    }

    /// Requests a serialized v0 swap transaction for live copy-trading (`wrapAndUnwrapSol = true`).
    /// When `jito_tip_lamports > 0`, Jupiter natively embeds a Jito tip instruction so the tx lands via Jito AMS + RPC.
    pub async fn build_swap_tx_for_trade(
        &self,
        quote: &JupiterQuoteResponse,
        user_pubkey: &str,
        priority_fee_lamports: u64,
        jito_tip_lamports: u64,
    ) -> Result<JupiterSwapResponse, reqwest::Error> {
        let url = format!("{}/swap", self.base_url);
        let fee_val = if jito_tip_lamports > 0 {
            serde_json::json!({ "jitoTipLamports": jito_tip_lamports })
        } else {
            serde_json::json!(priority_fee_lamports)
        };
        let body = serde_json::json!({
            "quoteResponse": quote,
            "userPublicKey": user_pubkey,
            "wrapAndUnwrapSol": true,
            "dynamicComputeUnitLimit": true,
            "prioritizationFeeLamports": fee_val,
        });
        self.apply_auth(self.http.post(&url).json(&body))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
    }

    /// Requests a serialized low-fee swap transaction from Jupiter V6 `/swap` (`wrapAndUnwrapSol = false`).
    pub async fn build_swap_tx(
        &self,
        quote: &JupiterQuoteResponse,
        user_pubkey: &str,
        max_priority_fee_lamports: u64,
    ) -> Result<JupiterSwapResponse, reqwest::Error> {
        let url = format!("{}/swap", self.base_url);
        let body = serde_json::json!({
            "quoteResponse": quote,
            "userPublicKey": user_pubkey,
            "wrapAndUnwrapSol": false,
            "dynamicComputeUnitLimit": true,
            "prioritizationFeeLamports": max_priority_fee_lamports,
        });
        self.apply_auth(self.http.post(&url).json(&body))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
    }
}
