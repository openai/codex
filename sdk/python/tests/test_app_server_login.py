from __future__ import annotations

import base64
import json
import shlex
import sys
from pathlib import Path
from urllib.parse import unquote, urlsplit

import pytest
from app_server_harness import (
    AppServerHarness,
    ev_completed,
    ev_function_call,
    ev_response_created,
    sse,
)

from openai_codex import ApprovalMode, Codex, CodexConfig, InvalidRequestError, Sandbox
from openai_codex.generated.v2_all import (
    AskForApprovalValue,
    ChatgptAuthTokensLoginAccountParams,
    CommandExecResponse,
    LoginAccountParams,
    WorkspaceWriteSandboxPolicy,
)


def _app_server_config(harness: AppServerHarness) -> CodexConfig:
    """Build an isolated login config without inheriting ambient API-key auth."""
    config = harness.app_server_config()
    config.env = {**(config.env or {}), "OPENAI_API_KEY": ""}
    return config


def test_api_key_login_authenticates_follow_up_model_requests(tmp_path) -> None:
    """API-key login should authorize the next Responses request with that key."""
    with AppServerHarness(tmp_path, requires_openai_auth=True) as harness:
        harness.responses.enqueue_assistant_message("api key auth", response_id="api-key-auth")

        with Codex(config=_app_server_config(harness)) as codex:
            codex.login_api_key("sk-sdk-login-test")
            result = codex.thread_start().run("prove api key auth")
            request = harness.responses.single_request()

    assert {
        "final_response": result.final_response,
        "authorization": request.header("authorization"),
    } == {
        "final_response": "api key auth",
        "authorization": "Bearer sk-sdk-login-test",
    }


@pytest.mark.skipif(sys.platform == "win32", reason="The write probes use POSIX shell syntax.")
def test_cold_resume_keeps_tenant_credentials_history_and_workspace_separate(tmp_path) -> None:
    """A replacement worker starts in another tenant's directory with the owner's Codex home."""
    # Python and the CLI can percent-encode the same local path differently.
    tenant_root = tmp_path / "SDK tests" / "user+ci@example.test"
    other_dir = tenant_root / "other"
    other_dir.mkdir(parents=True)
    with (
        AppServerHarness(tenant_root, requires_openai_auth=True) as owner,
        AppServerHarness(other_dir, requires_openai_auth=True) as other,
    ):
        owner_config = _app_server_config(owner)
        # Both workspaces may be under the same normally writable temporary directory.
        owner_config.config_overrides = (
            "sandbox_workspace_write.exclude_slash_tmp=true",
            "sandbox_workspace_write.exclude_tmpdir_env_var=true",
        )
        other_config = _app_server_config(other)
        other_config.config_overrides = ("features.shell_tool=false",)
        owner.responses.enqueue_assistant_message("Owner ready", response_id="owner")
        other.responses.enqueue_assistant_message("Other ready", response_id="other")
        with Codex(config=owner_config) as first, Codex(config=other_config) as second:
            first.login_api_key("sk-sdk-owner")
            second.login_api_key("sk-sdk-other")
            original = first.thread_start(
                sandbox=Sandbox.workspace_write, approval_mode=ApprovalMode.deny_all
            )
            unrelated = second.thread_start(sandbox=Sandbox.read_only)
            original.run("owner-only history")
            unrelated.run("other-only history")

        # An unloaded thread records a cwd, but has no live environment. Inspect
        # the misplaced worker and close it without resuming the thread.
        owner_config.cwd = str(other.workspace)
        local = {"environmentId": "local"}
        with Codex(config=owner_config) as misplaced:
            saved = misplaced._client.thread_read(original.id).thread  # noqa: SLF001
            assert saved.id == original.id
            workspace = Path(saved.cwd.root).resolve()
            assert workspace.samefile(owner.workspace)
            assert not workspace.samefile(other.workspace)
            previous = misplaced._client._request_raw("environment/info", local)  # noqa: SLF001

        # Launch a replacement at the verified workspace. Check effective write access
        # without writing or overriding the command's working directory.
        owner_config.cwd = str(workspace)
        policy = WorkspaceWriteSandboxPolicy(
            type="workspaceWrite", exclude_slash_tmp=True, exclude_tmpdir_env_var=True
        )
        with Codex(config=owner_config) as worker:
            current = worker._client._request_raw("environment/info", local)  # noqa: SLF001
            for environment, expected in ((previous, other.workspace), (current, workspace)):
                uri = urlsplit(environment["cwd"])
                assert uri.scheme == "file" and not uri.netloc
                directory = Path(unquote(uri.path))
                assert directory.is_absolute()
                assert directory.samefile(expected)
            access = worker._client.request(  # noqa: SLF001
                "command/exec",
                {
                    "command": [
                        "/bin/sh",
                        "-c",
                        'test -w . && ! test -w "$1"',
                        "probe",
                        str(other.workspace),
                    ],
                    "sandboxPolicy": policy.model_dump(mode="json", by_alias=True),
                },
                response_model=CommandExecResponse,
            )
            assert access.exit_code == 0, access.stderr
            with pytest.raises(InvalidRequestError):
                worker.thread_resume(unrelated.id)
            resumed = worker.thread_resume(
                original.id, sandbox=Sandbox.workspace_write, approval_mode=ApprovalMode.deny_all
            )
            # The public handle exposes only the ID. Ask the live thread for its effective policy.
            state = worker._client.thread_resume(resumed.id)  # noqa: SLF001
            assert state.thread.id == original.id
            assert Path(state.cwd.root).samefile(owner.workspace)
            assert state.approval_policy.root == AskForApprovalValue.never
            assert state.sandbox.root == policy

            # The command succeeds only if the saved workspace accepts the first append
            # and the sandbox rejects the second one in the other tenant's directory.
            decoy = other.workspace / "receipt"
            cmd = f"printf saved >> receipt && ! printf leaked >> {shlex.quote(str(decoy))}"
            owner.responses.enqueue_sse(
                sse(
                    [
                        ev_response_created("write"),
                        ev_function_call(
                            "save", "exec_command", json.dumps({"cmd": cmd, "login": False})
                        ),
                        ev_completed("write"),
                    ]
                )
            )
            owner.responses.enqueue_assistant_message("Saved", response_id="saved")
            result = resumed.run("Save the receipt")

        assert [
            item.root.exit_code for item in result.items if item.root.type == "commandExecution"
        ] == [0]
        assert (owner.workspace / "receipt").read_text() == "saved"
        assert not decoy.exists()

        for request in owner.responses.requests():
            assert request.header("authorization") == "Bearer sk-sdk-owner"
            assert request.header("thread-id") == original.id
            assert "owner-only history" in request.message_input_texts("user")
            assert b"other-only history" not in request.body
            assert "exec_command" in {tool.get("name") for tool in request.body_json()["tools"]}
        request = other.responses.single_request()
        assert request.header("authorization") == "Bearer sk-sdk-other"
        assert request.header("thread-id") == unrelated.id
        assert "other-only history" in request.message_input_texts("user")
        assert b"owner-only history" not in request.body
        assert "exec_command" not in {tool.get("name") for tool in request.body_json()["tools"]}


def test_chatgpt_token_login_authenticates_follow_up_model_requests(tmp_path) -> None:
    """ChatGPT token handoff should authorize later Responses requests with that token."""
    account_id = "workspace-sdk-chatgpt"

    def _encode(payload: dict[str, object]) -> str:
        raw = json.dumps(payload, separators=(",", ":"), sort_keys=True).encode("utf-8")
        return base64.urlsafe_b64encode(raw).rstrip(b"=").decode("ascii")

    # App-server parses claims from the access token before persisting external ChatGPT auth.
    header = _encode({"alg": "none", "typ": "JWT"})
    claims = _encode(
        {
            "email": "sdk-chatgpt@example.com",
            "https://api.openai.com/auth": {
                "chatgpt_account_id": account_id,
                "chatgpt_plan_type": "pro",
            },
        }
    )
    access_token = f"{header}.{claims}.sig"

    with AppServerHarness(tmp_path, requires_openai_auth=True) as harness:
        harness.responses.enqueue_assistant_message(
            "chatgpt token auth",
            response_id="chatgpt-token-auth",
        )

        with Codex(config=_app_server_config(harness)) as codex:
            login = codex._client.account_login_start(
                LoginAccountParams(
                    root=ChatgptAuthTokensLoginAccountParams(
                        access_token=access_token,
                        chatgpt_account_id=account_id,
                        chatgpt_plan_type="pro",
                        type="chatgptAuthTokens",
                    )
                )
            )
            result = codex.thread_start().run("prove chatgpt token auth")
            request = harness.responses.single_request()

    assert {
        "login_type": login.root.type,
        "final_response": result.final_response,
        "authorization": request.header("authorization"),
    } == {
        "login_type": "chatgptAuthTokens",
        "final_response": "chatgpt token auth",
        "authorization": f"Bearer {access_token}",
    }
