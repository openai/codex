# SSH portal transport

Use `codex tcp-tunnel --environment-id ENV` as an OpenSSH `ProxyCommand`. The helper prefers QUIC/HTTP/3, starts TLS/HTTP/2 after 250 ms, and selects the first authenticated CONNECT accepted by the verified gateway. A single ten-second setup deadline covers transport, credential retrieval, and admission. SSH bytes are never replayed across transports.

When standard HTTPS proxy settings select a proxy, the helper uses that route without attempting direct QUIC. It honors `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`, and supported OS proxy configuration, tunnels to the gateway, and verifies the gateway's TLS certificate before sending the admission credential. Direct TCP races resolved addresses through TLS and HTTP/2 readiness.

Native OAuth falls back automatically. Leave `--transport` unset (the default
is `auto`). If HTTP/3 CONNECT is blocked, the TCP attempt can still succeed.
If HTTP/2 CONNECT is also blocked, the helper retries once over WebSocket.
A block means 405, 501, or 403 with `Server: Zscaler/...`. An ordinary 401 or
403 stops setup. If TLS selects HTTP/1.1, the helper uses WebSocket directly.
All attempts share the gateway, proxy, TLS trust, credential and ten-second
deadline. An explicit HTTP proxy must still allow the outer tunnel to the gateway.

For diagnostics, `--transport websocket` forces the upgrade and
`--transport connect` restricts the helper to H3/H2.

The upgrade is a GET to `/v1/tcp-tunnel` with the native OAuth headers and
the `portals-tcp-v1` subprotocol. Each binary message carries up to 64 KiB.
An empty binary message signals EOF in that direction. Either side can finish
writing first. Remote EOF closes the pipe to SSH while any remaining upload
continues. The gateway closes the WebSocket after both directions finish.

Desktop uses the same stdio path with a one-use `--token-file` in a private directory. OAuth uses the environment ID and published port. Legacy JWT admission uses `--target IP:PORT` and stays on CONNECT. The helper reads and removes the token file only after verifying the gateway. SSH owns each helper process. Multiplexing belongs to OpenSSH ControlMaster.

On Linux, run `codex-rs/tcp-tunnel/tests/real-ssh.sh` to verify a complete upload and a remote exit with local stdin still open through a real OpenSSH server and HTTP/3 tunnel. It requires OpenSSH, Python, `timeout`, and the normal Rust test tools.
