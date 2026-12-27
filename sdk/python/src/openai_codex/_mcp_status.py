"""Public MCP inventory derived from the runtime's credential-bearing response."""

from dataclasses import dataclass, field

from .generated.v2_all import (
    ListMcpServerStatusResponse,
    McpAuthStatus,
    McpServerConnectionStatus,
    McpServerStatus as WireStatus,
)

# Extensions, metadata and even discovery errors can contain endpoint credentials.
# Only report standard capability names, never server-supplied keys or values.
_CAPABILITIES = ("completions", "logging", "prompts", "resources", "tasks", "tools")


@dataclass(frozen=True, slots=True)
class McpServerStatus:
    """One MCP registration. Missing runtime or discovery information is None."""

    name: str = field(repr=False)
    environment_id: str | None = field(repr=False)
    auth_status: McpAuthStatus
    runtime_status: McpServerConnectionStatus | None
    tools: tuple[str, ...] = field(repr=False)
    capabilities: tuple[str, ...] | None
    tool_discovery_failed: bool | None

    @classmethod
    def _from_wire(cls, server: WireStatus) -> "McpServerStatus":
        capabilities = server.server_capabilities
        return cls(
            name=server.name,
            environment_id=server.environment_id,
            auth_status=server.auth_status,
            runtime_status=server.runtime_status,
            tools=tuple(sorted(server.tools)),
            capabilities=(
                tuple(name for name in _CAPABILITIES if name in capabilities)
                if isinstance(capabilities, dict)
                else None
            ),
            tool_discovery_failed=(
                server.tools_error is not None if "tools_error" in server.model_fields_set else None
            ),
        )


@dataclass(frozen=True, slots=True)
class McpServerStatusPage:
    """One page of registrations and the opaque cursor for the next page, if any."""

    data: tuple[McpServerStatus, ...]
    next_cursor: str | None = field(repr=False)

    @classmethod
    def _from_wire(cls, page: ListMcpServerStatusResponse) -> "McpServerStatusPage":
        return cls(
            tuple(McpServerStatus._from_wire(server) for server in page.data), page.next_cursor
        )
