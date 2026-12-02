#![cfg(test)]

use codex_login::WorkloadIdentityAccount;

use super::workload_identity_status;

#[test]
fn workload_identity_status_shows_chatgpt_principal_workspace_and_email() {
    let account = WorkloadIdentityAccount::Chatgpt {
        principal_id: "user-one".to_string(),
        workspace_id: "workspace-one".to_string(),
        email: Some("service@example.com".to_string()),
    };

    insta::assert_snapshot!(workload_identity_status(Some(account)), @r"
    Logged in using workload identity
    ChatGPT principal ID: user-one
    Workspace ID: workspace-one
    Account email: service@example.com
    ");
}

#[test]
fn workload_identity_status_shows_chatgpt_identity_without_email() {
    let account = WorkloadIdentityAccount::Chatgpt {
        principal_id: "user-one".to_string(),
        workspace_id: "workspace-one".to_string(),
        email: None,
    };

    insta::assert_snapshot!(workload_identity_status(Some(account)), @r"
    Logged in using workload identity
    ChatGPT principal ID: user-one
    Workspace ID: workspace-one
    ");
}

#[test]
fn workload_identity_status_shows_api_service_account_and_project() {
    let account = WorkloadIdentityAccount::Api {
        service_account_id: "service-account-one".to_string(),
        project_id: "project-one".to_string(),
    };

    insta::assert_snapshot!(workload_identity_status(Some(account)), @r"
    Logged in using workload identity
    API service account ID: service-account-one
    API project ID: project-one
    ");
}
