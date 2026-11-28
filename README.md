# opencode-proxy

`opencode-proxy` is a local HTTP proxy that forwards OpenAI-compatible requests to the OpenCode service. It removes the `/opencode/go` prefix from each request path and adds the `x-opencode-session` header.

```
Client --> http://127.0.0.1:8787/opencode/go/v1/chat/completions
       --> https://opencode.ai/zen/go/v1/chat/completions
```

## Forwarding Rules

The proxy forwards only requests under `/opencode/go`. After removing this prefix, it appends the remaining path and query string to the upstream URL:

```
/opencode/go/v1/chat/completions?stream=true  -->  <upstream>/v1/chat/completions?stream=true
/opencode/go                                   -->  <upstream>/
Any other path                                 -->  Return 404 without forwarding
```

The proxy preserves the request method, original request body bytes, and headers other than those required for HTTP transport. `Host` and `Content-Length` are handled according to the actual transmission requirements, and `x-opencode-session` is set as described in “Session Identifier.”

The upstream status code, headers, and response body are returned directly to the client. Streaming responses are forwarded as data arrives without waiting for the complete response.

`/healthz` and `/stats` are provided by the proxy itself and are not forwarded upstream. Other paths outside the mount point return 404 and cause a warning to be logged; such requests usually indicate an incorrect client `base_url` configuration.

## Installation and Startup

Run the following command in the project root directory:

```sh
cargo run --release
```

The service listens on `127.0.0.1:8787` by default. Set the client's `base_url` to:

```
http://127.0.0.1:8787/opencode/go/v1
```

Ensure that the `OPENCODE_API_KEY` environment variable contains a valid API key, then use the following command to check the service:

```sh
curl http://127.0.0.1:8787/opencode/go/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -H 'Authorization: Bearer '"$OPENCODE_API_KEY" \
  -d '{"model":"glm-5.2","stream":true,"messages":[{"role":"user","content":"hi"}]}'
```

## Session Identifier

If a request does not contain `x-opencode-session`, the proxy generates and adds this header automatically. If the client already provides it, the proxy preserves its value.

An automatically generated identifier uses the first available calculation source in the following order:

1. The `x-conversation-id` request header.
2. The `user` field in the request body.
3. The first `user` message in the conversation.
4. The complete request body.

Clients should provide `x-conversation-id` explicitly to keep the identifier stable within a conversation. This is particularly important if the client removes earlier history messages, because doing so can change the first `user` message.

## Command-Line Options

All options have default values and may be omitted:

| Option | Default | Description |
| ------ | ------- | ----------- |
| `--listen <ADDR>` | `127.0.0.1:8787` | Local listen address. |
| `--upstream <URL>` | `https://opencode.ai/zen/go` | Base URL of the upstream service. |
| `--session-header <NAME>` | `x-opencode-session` | Name of the header used to convey the session identifier. |
| `--conversation-header <NAME>` | `x-conversation-id` | Name of the request header from which the session identifier calculation source is read. |
| `--keepwarm-secs <SECS>` | `45` (`0` disables this function) | Number of seconds an upstream connection must remain idle before a connection maintenance request is sent. |

Use `-h/--help` to view help and `-V/--version` to view the version. Option values are validated at startup. Invalid values produce an error and cause the program to exit.

## Security Considerations

The proxy itself provides neither authentication nor access control. Client `Authorization` headers are forwarded upstream, and `/healthz` and `/stats` do not require authentication.

The default listen address permits access only from the local machine. If `--listen` is set to `0.0.0.0` or another non-loopback address, other hosts on the network may be able to consume the upstream API quota and access the proxy endpoints. Before exposing the service to other hosts, configure authentication, access control, and firewall rules in an external layer.

## Logging and Health Checks

The `RUST_LOG` environment variable controls the log level and defaults to `opencode_proxy=info`. For example:

```sh
RUST_LOG=opencode_proxy=debug cargo run --release -- --listen 127.0.0.1:8899
```

Log timestamps use the local time zone, include the UTC offset, and retain microseconds.

`GET /healthz` returns the plain text `ok` and can be used to check whether the service is ready:

```sh
curl http://127.0.0.1:8787/healthz
```

## Configuring a systemd User Service

`deploy/opencode-proxy.service` is a user-level systemd unit file. The service runs as the current user, listens only on the loopback address by default, and does not require root privileges.

Run the following commands to install the program and enable the service:

```sh
cargo install --path . --root ~/.local
install -Dm644 deploy/opencode-proxy.service ~/.config/systemd/user/opencode-proxy.service
systemctl --user daemon-reload
systemctl --user enable --now opencode-proxy
```

| Action | Command |
| ------ | ------- |
| View logs | `journalctl --user -u opencode-proxy -f` |
| View service status | `systemctl --user status opencode-proxy` |
| Restart the service | `systemctl --user restart opencode-proxy` |
| Stop the service | `systemctl --user stop opencode-proxy` |
| Allow the service to run while the user is logged out | `loginctl enable-linger $USER` |

To change the log level or startup arguments, run:

```sh
systemctl --user edit opencode-proxy
```

For example, the following configuration sets the log level to `debug` and changes the listen port to `8899`:

```ini
[Service]
Environment=RUST_LOG=opencode_proxy=debug
ExecStart=
ExecStart=%h/.local/bin/opencode-proxy --listen 127.0.0.1:8899
```

Restart the service after saving the configuration:

```sh
systemctl --user restart opencode-proxy
```

Custom settings should be saved using the method above. Do not modify `deploy/opencode-proxy.service` directly, because updating the project could overwrite those changes.

## Statistics Endpoint

`GET /stats` returns statistics including request counts, process uptime, and output text measurements:

```sh
curl -s http://127.0.0.1:8787/stats
```

```json
{
  "status": "success",
  "data": {
    "uptime_secs": 300.0,
    "requests_total": 42,
    "tokens_total": 15234,
    "tokens_reported": true,
    "tps": 86.4,
    "tps_overall": 50.8,
    "window": { "secs": 60.0, "requests": 21, "tokens": 5184 },
    "averages": { "ttft_ms": 420.0, "tokens_per_sec": 42.1 }
  }
}
```

Only requests for which the upstream returns a 2xx status are included. Local endpoint requests, upstream non-2xx responses, and connection failures do not increase request counts or output measurements.

| Field | Description |
| ----- | ----------- |
| `tps` | Average output rate over the last 60 seconds. |
| `tps_overall` | Average output rate since the process started, including periods without request activity. |
| `averages.tokens_per_sec` | Total output measurement in the statistics window divided by the time spent generating output. |
| `averages.ttft_ms` | Average time from sending a request to receiving the first response byte, in milliseconds. |
| `tokens_reported` | Whether all output measurements came from upstream reports; `false` indicates that estimated values were used. |

Statistics use values reported by the upstream whenever available. If the upstream does not provide a measurement, the proxy estimates it from the response content. If no measurement can be obtained, the value is recorded as 0.

## Error Responses

Error responses generated by the proxy use a JSend structure. For example, when the upstream service cannot be reached:

```json
{ "status": "error", "code": 502, "message": "upstream request failed: ..." }
```

This structure is used only for errors generated by the proxy itself. Upstream responses are returned directly without adding or modifying an outer structure.

## Usage Limits

- The maximum request body size is 64 MiB. The proxy must read the complete request body before it can generate the session identifier.
- A non-streaming response is included in output measurements only when its body does not exceed 1 MiB. Larger responses are still forwarded, but their measurements are not included in the statistics.
- `/stats` and `/healthz` have no access control and must not be exposed directly to untrusted networks.

## License

This project is distributed under the BSD 3-Clause License. See [LICENSE](LICENSE) for details.
