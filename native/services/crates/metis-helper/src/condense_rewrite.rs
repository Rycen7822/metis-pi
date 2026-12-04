//! Rewrite economics use the shared BPE encoder, not the session index.
use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::bpe::{BpeService, TokenCompareRequest};

const FORECAST_CACHE_HIT: f64 = 0.98;
const FORECAST_GROWTH_TOKENS: f64 = 2000.0;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RewritePriceSpec {
    pub input: f64,
    pub cache_read: f64,
    #[serde(default)]
    pub cache_write: Option<f64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RewriteCandidateInput {
    pub id: String,
    pub before_texts: Vec<String>,
    pub after_texts: Vec<String>,
    pub pi_before: f64,
    pub pi_after: f64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CondensePlanRewriteRequest {
    pub encoder_path: String,
    pub candidates: Vec<RewriteCandidateInput>,
    pub current_tokens: f64,
    pub prefix_tokens: f64,
    pub prices: RewritePriceSpec,
    #[serde(default = "default_forecast_requests")]
    pub forecast_requests: u32,
    #[serde(default)]
    pub min_gain_tokens: f64,
    #[serde(default)]
    pub min_gain_fraction: f64,
}

fn default_forecast_requests() -> u32 {
    3
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RewriteCandidatePlan {
    pub id: String,
    pub pi_delta: f64,
    pub proxy_before: usize,
    pub proxy_after: usize,
    pub proxy_delta: i64,
    pub cold_cost: f64,
    pub forecast_savings: f64,
    pub net_savings: f64,
    pub admitted: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CondensePlanRewriteResponse {
    pub plans: Vec<RewriteCandidatePlan>,
}

pub fn plan_rewrite(
    bpe: &mut BpeService,
    req: CondensePlanRewriteRequest,
) -> Result<CondensePlanRewriteResponse> {
    let mut plans = Vec::with_capacity(req.candidates.len());
    for cand in req.candidates {
        let cmp = bpe.token_compare(TokenCompareRequest {
            encoder_path: req.encoder_path.clone(),
            before: cand.before_texts,
            after: cand.after_texts,
            absolute: true,
        })?;
        let proxy_before = cmp.before.unwrap_or(0);
        let proxy_after = cmp.after.unwrap_or(0);
        let proxy_delta = cmp.delta;
        let gain = (proxy_before as f64 - proxy_after as f64).max(0.0);
        let before = req.current_tokens.max(cand.pi_before).max(gain);
        let cold = compute_cold_cost(before, gain, req.prefix_tokens, &req.prices);
        let savings =
            compute_forecast_savings(before, gain, req.forecast_requests.max(1), &req.prices);
        let net_savings = savings - cold;
        let min_required = req
            .min_gain_tokens
            .max(before * req.min_gain_fraction.max(0.0));
        let admitted = gain >= min_required && net_savings > 0.0;
        plans.push(RewriteCandidatePlan {
            id: cand.id,
            pi_delta: cand.pi_before - cand.pi_after,
            proxy_before,
            proxy_after,
            proxy_delta,
            cold_cost: cold,
            forecast_savings: savings,
            net_savings,
            admitted,
        });
    }
    Ok(CondensePlanRewriteResponse { plans })
}

fn request_cost(tokens: f64, available: f64, price: &RewritePriceSpec, miss_price: f64) -> f64 {
    let cached = (tokens * FORECAST_CACHE_HIT).min(available).max(0.0);
    cached * price.cache_read + (tokens - cached).max(0.0) * miss_price
}

fn compute_cold_cost(before: f64, gain: f64, prefix: f64, price: &RewritePriceSpec) -> f64 {
    let write = price.cache_write.unwrap_or(price.input);
    let miss = price.input.max(write);
    request_cost((before - gain).max(0.0), prefix, price, miss)
        - request_cost(before, before, price, price.input)
}

fn compute_forecast_savings(
    before: f64,
    gain: f64,
    requests: u32,
    price: &RewritePriceSpec,
) -> f64 {
    let after = (before - gain).max(0.0);
    let mut savings = 0.0;
    for r in 1..=requests {
        let rf = r as f64;
        let curr_after = after + rf * FORECAST_GROWTH_TOKENS;
        let prev_after = after + (rf - 1.0) * FORECAST_GROWTH_TOKENS;
        savings += request_cost(curr_after + gain, prev_after + gain, price, price.input)
            - request_cost(curr_after, prev_after, price, price.input);
    }
    savings
}
