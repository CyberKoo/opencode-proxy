# opencode-proxy

`opencode-proxy` 是一个本地 HTTP 代理，用于将 OpenAI 兼容请求转发至 OpenCode 服务。代理会移除请求路径中的 `/opencode/go` 前缀，并添加 `x-opencode-session` 头字段。

```
客户端 --> http://127.0.0.1:8787/opencode/go/v1/chat/completions
       --> https://opencode.ai/zen/go/v1/chat/completions
```

## 转发规则

代理仅转发 `/opencode/go` 下的请求。移除该前缀后，剩余路径和查询字符串被附加到上游地址之后：

```
/opencode/go/v1/chat/completions?stream=true  -->  <upstream>/v1/chat/completions?stream=true
/opencode/go                                   -->  <upstream>/
其他路径                                        -->  返回 404，不转发
```

代理保留请求方法、请求体的原始字节以及除必要传输字段外的头字段。`Host` 和 `Content-Length` 根据实际 HTTP 传输需要处理，`x-opencode-session` 按“会话标识”一节所述规则设置。

上游响应的状态码、头字段和响应体直接返回给客户端。流式响应在数据到达后立即转发，不等待完整响应。

`/healthz` 和 `/stats` 是代理自身提供的接口，不会转发至上游。其他不属于挂载点的路径返回 404，并记录警告日志；此类请求通常表示客户端的 `base_url` 配置有误。

## 安装与启动

在项目根目录执行：

```sh
cargo run --release
```

服务默认监听 `127.0.0.1:8787`。将客户端的 `base_url` 设置为：

```
http://127.0.0.1:8787/opencode/go/v1
```

确保环境变量 `OPENCODE_API_KEY` 已设置为有效的 API 密钥，然后可以使用以下命令检查服务：

```sh
curl http://127.0.0.1:8787/opencode/go/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -H 'Authorization: Bearer '"$OPENCODE_API_KEY" \
  -d '{"model":"glm-5.2","stream":true,"messages":[{"role":"user","content":"hi"}]}'
```

## 会话标识

如果请求中没有 `x-opencode-session`，代理会自动生成并添加该头字段。如果客户端已经提供，代理保留其值。

自动生成的标识按照以下优先级选择计算依据：

1. 请求头 `x-conversation-id`。
2. 请求体中的 `user` 字段。
3. 会话中的首条 `user` 消息。
4. 完整请求体。

为保持同一会话的标识稳定，建议客户端明确提供 `x-conversation-id`。如果客户端会删除早期历史消息，首条 `user` 消息可能发生变化，此时更应使用该请求头。

## 命令行参数

所有参数均有默认值，可以不提供参数直接启动：

| 参数 | 默认值 | 说明 |
| ---- | ------ | ---- |
| `--listen <ADDR>` | `127.0.0.1:8787` | 本地监听地址。 |
| `--upstream <URL>` | `https://opencode.ai/zen/go` | 上游服务的基础 URL。 |
| `--session-header <NAME>` | `x-opencode-session` | 用于传递会话标识的头字段名称。 |
| `--conversation-header <NAME>` | `x-conversation-id` | 从中读取会话标识计算依据的请求头字段名称。 |
| `--keepwarm-secs <SECS>` | `45`（`0` 表示禁用） | 上游连接空闲多少秒后发送连接维护请求。 |

使用 `-h/--help` 查看帮助，使用 `-V/--version` 查看版本。参数值在启动时进行校验，无效参数会导致程序输出错误信息并退出。

## 安全说明

代理本身不提供身份验证或访问控制。客户端的 `Authorization` 头字段会被转发至上游，`/healthz` 和 `/stats` 也不要求身份验证。

默认监听地址仅允许本机访问。如果将 `--listen` 设置为 `0.0.0.0` 或其他非回环地址，网络中的其他主机可能使用上游 API 配额并访问代理接口。对外提供服务前，应在外层配置身份验证、访问控制和防火墙规则。

## 日志与健康检查

日志级别通过环境变量 `RUST_LOG` 设置，默认值为 `opencode_proxy=info`。例如：

```sh
RUST_LOG=opencode_proxy=debug cargo run --release -- --listen 127.0.0.1:8899
```

日志时间戳使用本地时区，包含时区偏移量并保留微秒。

`GET /healthz` 返回纯文本 `ok`，可用于检查服务是否就绪：

```sh
curl http://127.0.0.1:8787/healthz
```

## 配置 systemd 用户服务

`deploy/opencode-proxy.service` 是用户级 systemd 单元文件。服务以当前用户身份运行，默认仅监听回环地址，不需要 root 权限。

执行以下命令安装程序并启用服务：

```sh
cargo install --path . --root ~/.local
install -Dm644 deploy/opencode-proxy.service ~/.config/systemd/user/opencode-proxy.service
systemctl --user daemon-reload
systemctl --user enable --now opencode-proxy
```

| 操作 | 命令 |
| ---- | ---- |
| 查看日志 | `journalctl --user -u opencode-proxy -f` |
| 查看服务状态 | `systemctl --user status opencode-proxy` |
| 重启服务 | `systemctl --user restart opencode-proxy` |
| 停止服务 | `systemctl --user stop opencode-proxy` |
| 允许用户未登录时继续运行服务 | `loginctl enable-linger $USER` |

如需修改日志级别或启动参数，请执行：

```sh
systemctl --user edit opencode-proxy
```

例如，以下配置将日志级别调整为 `debug`，并将监听端口改为 `8899`：

```ini
[Service]
Environment=RUST_LOG=opencode_proxy=debug
ExecStart=
ExecStart=%h/.local/bin/opencode-proxy --listen 127.0.0.1:8899
```

保存配置后重启服务：

```sh
systemctl --user restart opencode-proxy
```

自定义配置应通过上述方式保存，不要直接修改 `deploy/opencode-proxy.service`，以免更新项目时丢失修改。

## 统计接口

`GET /stats` 返回请求数量、运行时间和输出文本计量等统计信息：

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

仅上游返回 2xx 状态的请求计入统计。本地接口请求、上游非 2xx 响应和连接失败均不增加请求数或输出计量。

| 字段 | 说明 |
| ---- | ---- |
| `tps` | 最近 60 秒内的平均输出速率。 |
| `tps_overall` | 自进程启动以来的平均输出速率，包含未处理请求的时间。 |
| `averages.tokens_per_sec` | 统计窗口内的输出计量总数与实际生成时间的比值。 |
| `averages.ttft_ms` | 从发送请求到收到响应首字节的平均耗时，单位为毫秒。 |
| `tokens_reported` | 输出计量是否全部来自上游报告；使用估算值时为 `false`。 |

统计优先采用上游报告的数据。上游未提供计量时，代理根据响应内容进行估算；无法取得计量时记录为 0。

## 错误响应

代理自身生成的错误响应采用 JSend 结构。例如，无法连接上游服务时：

```json
{ "status": "error", "code": 502, "message": "upstream request failed: ..." }
```

该结构仅用于代理自身生成的错误。上游响应直接返回，不添加或修改外层结构。

## 使用限制

- 请求体最大为 64 MiB。代理需要读取完整请求体后才能生成会话标识。
- 非流式响应仅在响应体不超过 1 MiB 时参与输出计量；超过该大小不影响转发，但相应计量不会被统计。
- `/stats` 和 `/healthz` 没有访问控制，不应直接暴露给不可信网络。

## 许可证

本项目依据 BSD 3-Clause 许可证发布，详见 [LICENSE](LICENSE)。
