//! Read a single UTC monthly spend period from the configured provider.

use crate::auth::SharedAuthProvider;
use crate::endpoint::session::EndpointSession;
use crate::error::ApiError;
use crate::provider::Provider;
use codex_client::HttpTransport;
use http::HeaderMap;
use http::Method;
use serde::Deserialize;

const USAGE_RESPONSE_LIMIT: usize = 64 * 1024;
const NANOS_PER_USD: u128 = 1_000_000_000;

#[derive(Debug, PartialEq, Eq)]
pub struct CurrentUserSpend {
    pub used_usd: String,
    pub limit_usd: Option<String>,
    pub used_percent: Option<i32>,
    pub reached: bool,
    pub period_start: i64,
    pub resets_at: i64,
}

#[derive(Deserialize)]
struct UsageResponse {
    reached: bool,
    usage_periods: [UsagePeriod; 1],
}

#[derive(Deserialize)]
struct UsagePeriod {
    period: Period,
    period_start: i64,
    period_end: i64,
    current_usage_amount: Amount,
    // Only an explicit null means uncapped.
    #[serde(deserialize_with = "Option::deserialize")]
    effective_usage_limit: Option<Amount>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Period {
    Month,
}

#[derive(Deserialize)]
struct Amount {
    amount: String,
    unit: Unit,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Unit {
    Usd,
}

fn parse_usd_nanos(value: &str) -> Option<u128> {
    let (whole, fraction) = value.split_once('.')?;
    if whole.is_empty()
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || !(2..=9).contains(&fraction.len())
        || !fraction.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    // Bounding whole dollars to u64 leaves room for both scaling and percentages in u128.
    let whole = whole.parse::<u64>().ok()?;
    let fraction_nanos = fraction.parse::<u128>().ok()? * 10_u128.pow(9 - fraction.len() as u32);
    Some(u128::from(whole) * NANOS_PER_USD + fraction_nanos)
}

fn decode_usage(body: &[u8]) -> Option<CurrentUserSpend> {
    let UsageResponse {
        reached,
        usage_periods: [period],
    } = serde_json::from_slice(body).ok()?;
    let UsagePeriod {
        period: Period::Month,
        period_start,
        period_end,
        current_usage_amount:
            Amount {
                amount: used_usd,
                unit: Unit::Usd,
            },
        effective_usage_limit,
    } = period;
    if period_end <= period_start || period_end.checked_sub(period_start).is_none() {
        return None;
    }
    let used = parse_usd_nanos(&used_usd)?;
    let limit_usd = effective_usage_limit.map(|amount| amount.amount);
    let used_percent = match &limit_usd {
        Some(amount) => {
            let limit = parse_usd_nanos(amount)?;
            Some(if used >= limit {
                100
            } else {
                // Match the ChatGPT backend's ties-to-even rounding at exact half percents.
                let scaled = used * 100;
                let percent = scaled / limit;
                let twice_remainder = (scaled % limit) * 2;
                let round_up = twice_remainder > limit
                    || (twice_remainder == limit && !percent.is_multiple_of(2));
                (percent + u128::from(round_up)) as i32
            })
        }
        None => None,
    };
    Some(CurrentUserSpend {
        used_usd,
        limit_usd,
        used_percent,
        reached,
        period_start,
        resets_at: period_end,
    })
}

pub async fn get_current_user_usage(
    transport: impl HttpTransport,
    provider: Provider,
    auth: SharedAuthProvider,
    request_url: String,
) -> Result<CurrentUserSpend, ApiError> {
    let session = EndpointSession::new(transport, provider, auth);
    let response = session
        .execute_with(
            Method::GET,
            "usage/me",
            HeaderMap::new(),
            /*body*/ None,
            |request| {
                request.url.clone_from(&request_url);
                request.response_body_limit_bytes = Some(USAGE_RESPONSE_LIMIT);
            },
        )
        .await?;
    decode_usage(&response.body).ok_or_else(|| ApiError::InvalidRequest {
        message: "Invalid monthly usage response from the gateway".into(),
    })
}

#[cfg(test)]
#[path = "usage_tests.rs"]
mod tests;
