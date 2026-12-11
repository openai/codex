//! Cross-login eligibility follows the Codex web switcher. A restricted membership
//! blocks adding or switching users even when a personal workspace is selected.

use crate::error_code::invalid_request;
use codex_app_server_protocol::JSONRPCErrorError;
use codex_backend_client::AccountEntry;
use codex_backend_client::AccountsCheckResponse;
use codex_protocol::account::PlanType;
use codex_protocol::auth::PlanType as AuthPlanType;

pub(super) fn check_account_switch_policy<'a>(
    memberships: &'a AccountsCheckResponse,
    selected_workspace: Option<&str>,
) -> Result<&'a AccountEntry, JSONRPCErrorError> {
    if !memberships.inventory_complete || !memberships.accounts.iter().all(allows_account_switching)
    {
        return Err(invalid_request(
            "Your workspace does not allow adding or switching accounts",
        ));
    }
    selected_commercial_workspace(memberships, selected_workspace)
}

pub(super) fn selected_commercial_workspace<'a>(
    memberships: &'a AccountsCheckResponse,
    selected_workspace: Option<&str>,
) -> Result<&'a AccountEntry, JSONRPCErrorError> {
    let mut matches = memberships.accounts.iter().filter(|account| {
        !account.id.is_empty() && Some(account.id.as_str()) == selected_workspace
    });
    let Some(account) = matches.next() else {
        return Err(invalid_request("The selected workspace is unavailable"));
    };
    if matches.next().is_some() || account.is_deactivated {
        return Err(invalid_request("The selected workspace is unavailable"));
    }
    if account.is_government_workspace() {
        return Err(invalid_request("Sign in to switch government workspaces"));
    }
    Ok(account)
}

fn allows_account_switching(account: &AccountEntry) -> bool {
    // WHAM reports the admin setting, which is also false for personal accounts.
    // Use the protocol's workspace categories until WHAM returns effective eligibility.
    match &account.plan_type {
        None => false,
        Some(AuthPlanType::Known(plan)) => {
            let plan = PlanType::from(*plan);
            if plan.is_team_like() {
                return account
                    .self_serve_business_account_switching_enabled
                    .unwrap_or(true);
            }
            !plan.is_workspace_account()
                || plan.is_education_like()
                || matches!(plan, PlanType::Sci | PlanType::SciPlus)
                || account.enable_account_switching == Some(true)
        }
        Some(AuthPlanType::Unknown(sku)) => {
            !sku.is_empty()
                && (matches!(
                    sku.as_str(),
                    "free_workspace"
                        | "rosalind_academic"
                        | "rosalind_academic_prolite"
                        | "quorum"
                        | "deprecated_edu"
                        | "k12"
                ) || account.enable_account_switching == Some(true))
        }
    }
}

#[cfg(test)]
#[path = "account_switching_policy_tests.rs"]
mod tests;
