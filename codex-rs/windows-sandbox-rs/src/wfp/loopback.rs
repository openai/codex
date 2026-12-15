//! Offline loopback blocks in the Codex sublayer, independent of Defender's permits.

use super::UserMatchCondition;
use super::add_filter;
use super::filter_specs::LOOPBACK_TCP;
use super::filter_specs::LOOPBACK_UDP;
use anyhow::Result;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::NetworkManagement::WindowsFilteringPlatform as wfp;

pub(super) fn install(
    engine: HANDLE,
    user: &UserMatchCondition,
    blocked_tcp: Option<&[(u16, u16)]>,
) -> Result<usize> {
    let Some(blocked_tcp) = blocked_tcp else {
        return Ok(0);
    };
    let mut ranges: Vec<_> = blocked_tcp
        .iter()
        .map(|&(low, high)| wfp::FWP_RANGE0 {
            valueLow: port(low),
            valueHigh: port(high),
        })
        .collect();
    let loopback = wfp::FWPM_FILTER_CONDITION0 {
        fieldKey: wfp::FWPM_CONDITION_FLAGS,
        matchType: wfp::FWP_MATCH_FLAGS_ALL_SET,
        conditionValue: wfp::FWP_CONDITION_VALUE0 {
            r#type: wfp::FWP_UINT32,
            Anonymous: wfp::FWP_CONDITION_VALUE0_0 {
                uint32: wfp::FWP_CONDITION_FLAG_IS_LOOPBACK,
            },
        },
    };
    let mut tcp_scope = vec![loopback];
    // Consecutive remote port conditions match any of these ranges. Keep the backing
    // range storage stable until Windows has copied both TCP filters.
    tcp_scope.extend(ranges.iter_mut().map(|range| wfp::FWPM_FILTER_CONDITION0 {
        fieldKey: wfp::FWPM_CONDITION_IP_REMOTE_PORT,
        matchType: wfp::FWP_MATCH_RANGE,
        conditionValue: wfp::FWP_CONDITION_VALUE0 {
            r#type: wfp::FWP_RANGE_TYPE,
            Anonymous: wfp::FWP_CONDITION_VALUE0_0 { rangeValue: range },
        },
    }));
    // The sandbox provider has no auto-start service. Leave these filters unowned
    // so the Base Filtering Engine keeps enforcing them across restarts.
    for spec in LOOPBACK_UDP {
        add_filter(engine, spec, user, /*provider*/ None, &[loopback])?;
    }
    if ranges.is_empty() {
        return Ok(LOOPBACK_UDP.len());
    }
    for spec in LOOPBACK_TCP {
        add_filter(engine, spec, user, /*provider*/ None, &tcp_scope)?;
    }
    Ok(LOOPBACK_UDP.len() + LOOPBACK_TCP.len())
}

fn port(value: u16) -> wfp::FWP_VALUE0 {
    wfp::FWP_VALUE0 {
        r#type: wfp::FWP_UINT16,
        Anonymous: wfp::FWP_VALUE0_0 { uint16: value },
    }
}
