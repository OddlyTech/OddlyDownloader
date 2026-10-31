# librqbit 9.1 调研

- 日期：2026-10-31
- 版本：librqbit 9.1.0（2026-10-29 发布，Apache-2.0）
- 资料来源：本机 cargo 缓存里的源码（`librqbit-9.1.0`、`librqbit-core-9.1.0`、`librqbit-tracker-comms-9.1.0`）和 docs.rs。下文的源码位置都相对于 `librqbit-9.1.0/src/`。

## 结论

- **可以直接配置**：注入 Tracker、每个任务的 peer 上限、连接和读写超时、请求窗口、上下行限速、DHT、LSD、uTP、UPnP 端口映射、SOCKS5 代理、自定义 peer id 和客户端名、只下载部分文件（下载中途也能改）、会话持久化和快速恢复。
- **内置但没有开关**：抢慢分片（相当于 end-game）；对任务的所有 Tracker 同时 announce。
- **没有，需要的话只能打补丁**：MSE/PE 加密、淘汰慢 peer、全局连接总数上限、建连速率控制、上传 choke 算法（对所有 peer 一律 unchoke）。
- **TLS**：关掉默认特性、只开 `rust-tls` 后，`Cargo.lock` 里没有 `openssl-sys` 和 `native-tls`，Linux 构建不需要 OpenSSL。

## 会话选项 `SessionOptions`

共 21 个字段，下表只列和怪下载有关的。

| 字段 | 默认 | 说明 |
|---|---|---|
| `dht` | 开启，持久化路由表 | 设为 `None` 关闭 DHT；可以指定 bootstrap 节点和端口 |
| `listen` | `None`，不接受入站连接 | 见下文"入站监听" |
| `connect` | `None` | SOCKS5 代理（`socks5://` 或 `socks5h://`）、是否允许 TCP 外连，以及 `peer_opts` |
| `peer_limit` | `None`，即每个任务 128 | 每个任务同时连接的 peer 数（`torrent_state/live/mod.rs:290`）。**没有全局总数上限** |
| `trackers` | 空 | 追加到每个任务的 Tracker |
| `ratelimits` | 不限速 | 全局上下行限速，基于 `governor` 令牌桶，运行中可修改 |
| `peer_id` | 随机生成，前缀 `-rQ…-` | 可以用 `generate_azereus_style` 换成自有前缀 |
| `client_name_and_version` | `rqbit X.Y.Z` | 写进 User-Agent 和扩展握手的客户端名 |
| `persistence` | `None` | 会话持久化到 JSON 文件夹（另有 postgres 特性） |
| `fastresume` | `false` | 重启时快速恢复，不重新校验 |
| `disable_local_service_discovery` | `false` | 关闭 LSD |
| `ipv4_only`、`bind_device_name` | — | 只用 IPv4；绑定指定网卡 |
| `blocklist_url`、`allowlist_url` | `None` | IP 黑名单、白名单 |
| `default_storage_factory` | 文件系统 | 可以换成自定义存储 |

### 入站监听 `ListenerOptions`

- 默认只监听 TCP（`TcpOnly`）。源码注释说，等 uTP 稳定后再改成默认开启。
- 默认监听 `[::]:0`。
- UPnP 端口映射默认关闭（`enable_upnp_port_forwarding = false`）。
- 待校验的入站握手默认最多 256 个。
- 只找到 UPnP 的实现，没有看到 NAT-PMP。

### peer 连接选项 `PeerConnectionOptions`

| 字段 | 默认 |
|---|---|
| `connect_timeout` | 10 秒 |
| `read_write_timeout` | 10 秒 |
| `keep_alive_interval` | 120 秒 |
| `max_request_window` | 128：每个 peer 最多保留多少个未完成的块请求，不超过对方声明的 reqq |

## 添加任务 `AddTorrentOptions`

字段：`paused`、`only_files_regex`、`only_files`、`overwrite`、`list_only`、`output_folder`、`sub_folder`、`peer_opts`、`force_tracker_interval`、`disable_trackers`、`ratelimits`（单任务限速）、`initial_peers`、`peer_limit`、`preferred_id`、`storage_factory`、`trackers`。

- **磁力链接**：`Session::add_torrent` 要等元数据取到之后才返回。
- **先看文件再决定**：设置 `list_only: true` 时，只取元数据，返回 `ListOnlyResponse`（文件列表、info hash、已发现的 peer），不开始下载。用户勾选文件后，再带 `only_files` 正式添加。
- **下载中改选文件**：`Session::update_only_files`（`session.rs:1631`）。
- **覆盖已有文件**：已存在的文件只有设置了 `overwrite` 才能续传或做种。

## 内部行为

- **分片调度**（`piece_tracker.rs:117-160`）：给空闲 peer 分配分片时，依次尝试：
  1. 从比它慢 10 倍以上的 peer 手里抢一个分片；
  2. 领一个新分片；
  3. 从比它慢 3 倍以上的 peer 手里抢一个分片。

  这相当于 end-game。基准测试里，每次运行会抢 300 到 900 次。
- **上传**：握手后立即向对方发 Unchoke（`peer_connection.rs:342`），没有 choke/unchoke 轮换。上传量只受限速约束；编译时开启 `disable-upload` 特性可以完全禁止上传。
- **Tracker**：对任务的所有 Tracker 并发 announce（`librqbit-tracker-comms` 里用 `FuturesUnordered`），不分 tier。支持 UDP、HTTP 和 HTTPS。`force_tracker_interval` 可以强制设定 announce 间隔。
- **统计**：`ManagedTorrent::stats()` 返回 `TorrentStats`，其中包括：
  - 状态
  - 每个文件的进度
  - 已下载、已上传和总字节数
  - `live` 部分：下载和上传速度、剩余时间，以及 peer 统计（queued、connecting、live、live_tcp、live_utp、live_socks、live_seeders、seen、dead、not_needed、steals）

  注意 `Speed.mbps` 的单位实际是 MiB/s。
- **加密**：在 librqbit 和 librqbit-peer-protocol 源码里搜索 mse、obfuscat、rc4、encrypt，都没有结果。

## 和「乱七八糟」加速手段对照

左列是 libtorrent 的做法，详见 [乱七八糟-磁力下载分析.md](乱七八糟-磁力下载分析.md)。

| 乱七八糟的做法 | librqbit 9.1 | 判断 |
|---|---|---|
| Tracker 订阅注入，并向所有 Tracker announce | `trackers` 字段，且本来就并发 announce | 可以直接做 |
| `connection_speed`、`torrent_connect_boost` 都是 200 | 没有对应设置，建连只受每任务信号量限制 | P3 基准不达标时再考虑补丁 |
| 全局连接上限 40000 | 只有每任务的 `peer_limit` | 用 `peer_limit`；全局上限由应用层控制 |
| 连接、握手、请求超时都是 5 秒 | `connect_timeout`、`read_write_timeout` | 可以直接配置 |
| 每 30 秒淘汰 5% 的慢 peer | 没有 | 需要补丁 |
| `whole_pieces_threshold=0`、非严格 end-game | 块级请求加抢慢分片 | 已经具备 |
| `max_out_request_queue=500` | `max_request_window`（默认 128） | 可以直接配置 |
| `unchoke_slots_limit=-1` | 本来就全部 unchoke | 已经具备 |
| MSE/PE 加密 | 没有 | 需要补丁，工作量大 |
| UPnP / NAT-PMP | 只有 UPnP | UPnP 可以直接做 |
| LSD | 有 | 可以直接做 |
| uTP | 有，但默认关闭，作者注明还不稳定 | 可以开启，需要实测 |
| 伪装成 qBittorrent | peer id 和客户端名都能自定义 | 不伪装（已定） |
