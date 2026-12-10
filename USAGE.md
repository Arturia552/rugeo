# rugeo

轻量级、离线优先的 IP 与经纬度地理位置查询 HTTP 服务，基于 Rust 与 Axum 构建，面向内网服务部署。

- `GET /v1/ip?ip=<IP>`: 基于本地 GeoLite2-City / GeoIP2-City MMDB 查询 IP 经纬度、国家代码、中英文国家名与 IANA 时区（MMDB 缺少时区但有坐标时自动通过离线引擎补齐）。仅读取显式 `ip` 查询参数，不读取代理头或来源 IP。
- `GET /v1/geo?lat=<lat>&lon=<lon>`: 基于内置离线国家边界（`country-boundaries`）与时区数据（`tzf-rs`）反查国家与时区。
- `GET /health`: 返回服务状态、MMDB 加载状态、当前更新模式与最近更新时间。

## 配置说明

从模板复制本地配置文件（`config.toml` 已在 `.gitignore` 与 `.dockerignore` 中排除，避免泄露凭证）：

```bash
cp config.example.toml config.toml
```

配置文件加载优先级（由高到低）：

1. 命令行参数 `--config <path>` / `-c <path>`（也支持 `--config=<path>` / `-c=<path>`）
2. 环境变量 `RUGEO_CONFIG`
3. 默认当前工作目录下的 `config.toml`

主要配置项（未知字段会在启动时报错）：

| 配置项 | 默认值 | 说明 |
| --- | --- | --- |
| `server.host` | `"0.0.0.0"` | 监听 IP 地址或 `"localhost"` |
| `server.port` | `8080` | 监听端口（需大于 0） |
| `mmdb.path` | `"data/GeoLite2-City.mmdb"` | 本地 MMDB 文件路径 |
| `mmdb.update.enabled` | `true` | 是否启用远程自动更新 |
| `mmdb.update.interval_hours` | `24` | 定时更新间隔（小时，需大于 0） |
| `mmdb.update.timeout_secs` | `60` | 单次下载超时（秒，需大于 0） |
| `mmdb.update.maxmind_edition_id` | `"GeoLite2-City"` | MaxMind 官方数据库版本 ID |
| `mmdb.update.maxmind_account_id` | `""` | MaxMind Account ID（需与 License Key 成对配置） |
| `mmdb.update.maxmind_license_key` | `""` | MaxMind License Key |
| `mmdb.update.custom_url` | `""` | 自定义 HTTP/HTTPS 下载地址（支持 `.mmdb`、`.mmdb.gz` 与 `.tar.gz`） |
| `logging.level` | `"info"` | 日志级别或 `EnvFilter` 表达式（如 `"info,rugeo=debug"`） |
| `logging.format` | `"compact"` | 日志格式：`compact`（别名 `text`）、`pretty`、`json` |

## MMDB 自动更新与静态模式

当 `mmdb.update.enabled = true` 时，更新模式按以下优先级解析：

1. `maxmind_official`: 同时配置了 `maxmind_account_id` 与 `maxmind_license_key`（只配置其一会在启动校验阶段失败），使用 Basic Auth 从 MaxMind 官方接口下载 `tar.gz` 并提取 `.mmdb`。
2. `custom_url`: 未配置 MaxMind 凭证但配置了 `custom_url`，自动识别并处理原始 `.mmdb`、`.mmdb.gz` 或 `.tar.gz` 归档，适合对接公共 CDN 镜像或内网制品库。
3. `static_local`（降级）: `enabled = true` 但未配置任何远程源时，自动降级为静态模式并打印告警日志。

设置 `mmdb.update.enabled = false` 可显式启用 `static_local` 静态模式，服务不会发起任何远程请求。

运行行为说明：

- 启动时优先加载本地 `mmdb.path`；若本地文件不存在或损坏，`static_local` 模式会直接退出，远程更新模式则会先执行一次初始下载再启动监听。
- 定时更新流程为：下载 -> 解压（若为 `.mmdb.gz` 或 `.tar.gz`）-> 内存校验 -> 同目录写临时文件并原子重命名 -> `ArcSwap` 无锁热切换。任意步骤失败都会保留现有数据库和磁盘文件。
- 日志与错误信息中的凭证、URL 用户信息与查询参数会自动脱敏。

## 本地启动

需要支持 Rust edition 2024 与 let-chains 的工具链（Rust 1.88+）。

1. 准备配置与 MMDB 文件：

   ```bash
   cp config.example.toml config.toml
   ```

   - 静态模式：设置 `mmdb.update.enabled = false`，并将 `GeoLite2-City.mmdb` 放到 `data/GeoLite2-City.mmdb`（或修改 `mmdb.path`）。
   - 自动更新模式：填写 `maxmind_account_id` / `maxmind_license_key` 或 `custom_url`。

2. 构建并运行：

   ```bash
   cargo build --release
   ./target/release/rugeo
   ```

3. 自定义配置路径启动：

   ```bash
   # 通过环境变量指定
   RUGEO_CONFIG=/path/to/config.toml ./target/release/rugeo

   # 通过命令行参数指定（优先级高于 RUGEO_CONFIG）
   ./target/release/rugeo --config /path/to/config.toml
   ```

服务监听 `SIGINT` 与 `SIGTERM` 信号，收到信号后会优雅停止 HTTP 服务和后台更新任务。

## API 调用示例

### 1. 健康检查

```bash
curl -s http://127.0.0.1:8080/health
```

`200 OK` 示例：

```json
{
  "status": "ok",
  "mmdb_loaded": true,
  "update_mode": "static_local",
  "mmdb_updated_at": "2026-12-10T05:00:00Z"
}
```

当 MMDB 未加载时返回 `503 Service Unavailable`（`status` 为 `"degraded"`，`mmdb_loaded` 为 `false`）。

### 2. IP 地理信息查询

```bash
# IPv4
curl -s "http://127.0.0.1:8080/v1/ip?ip=8.8.8.8"

# IPv6
curl -s -G --data-urlencode "ip=2400:3200::1" "http://127.0.0.1:8080/v1/ip"
```

`200 OK` 示例：

```json
{
  "ip": "8.8.8.8",
  "lat": 37.751,
  "lon": -97.822,
  "country_code": "US",
  "country_name_en": "United States",
  "country_name_zh": "美国",
  "time_zone": "America/Chicago"
}
```

部分命中（仅包含部分地理字段）仍返回 `200 OK`，缺失字段为 `null`；无匹配记录或记录无有效字段时返回 `404 Not Found`。

### 3. 经纬度反查

```bash
curl -s "http://127.0.0.1:8080/v1/geo?lat=39.9289&lon=116.3883"
```

`200 OK` 示例：

```json
{
  "lat": 39.9289,
  "lon": 116.3883,
  "country_code": "CN",
  "country_name_en": "China",
  "country_name_zh": "中国",
  "time_zone": "Asia/Shanghai"
}
```

`lat` 范围为 `[-90, 90]`，`lon` 范围为 `[-180, 180]`。公海坐标可能仅命中 `time_zone`（如 `Etc/GMT`），国家字段为 `null`。

### 4. 错误响应

所有错误均返回扁平 JSON：

```json
{
  "error": "invalid_ip",
  "message": "invalid IP address 'not-an-ip'"
}
```

| HTTP 状态码 | `error` 值 | 说明 |
| --- | --- | --- |
| `400` | `bad_request` | 缺少必填参数、参数重复或查询串格式错误 |
| `400` | `invalid_ip` | IP 地址为空或格式非法 |
| `400` | `invalid_coordinates` | 经纬度非有限数值或超出合法范围 |
| `404` | `not_found` | 未命中记录或路由不存在 |
| `503` | `service_unavailable` | MMDB 数据库未就绪 |
| `500` | `internal_error` | 服务端内部错误（不向客户端暴露内部细节） |

## Docker 构建与运行

### 镜像约定

- 二进制路径：`/app/rugeo`（`ENTRYPOINT ["/app/rugeo"]`）
- 工作目录：`/app`
- 非 root 运行用户：`rugeo`（UID `10001`，GID `10001`）
- 暴露端口：`8080`
- 默认配置文件环境变量：`RUGEO_CONFIG=/app/config.toml`
- 默认 MMDB 数据目录：`/app/data`（与配置模板中 `mmdb.path = "data/GeoLite2-City.mmdb"` 一致）

### 构建镜像

如使用 Release 提供的 Linux amd64 镜像，下载对应版本的附件后即可导入。例如：

```bash
docker load -i rugeo-v0.1.0-linux-amd64.tar.gz
```

导入后的镜像名为 `rugeo:v0.1.0`，可用在下方运行命令中。也可以从源码构建：

```bash
docker build -t rugeo:latest .
```

### 运行容器（静态本地模式）

将准备好的 `config.toml`（设置 `mmdb.update.enabled = false`）和包含 `GeoLite2-City.mmdb` 的 `data/` 目录只读挂载到容器：

```bash
docker run -d \
  --name rugeo \
  -p 8080:8080 \
  -v "$(pwd)/config.toml:/app/config.toml:ro" \
  -v "$(pwd)/data:/app/data:ro" \
  rugeo:latest
```

### 运行容器（自动更新模式）

自动更新需要在 MMDB 所在目录创建临时文件并执行原子重命名，因此必须挂载整个数据目录并确保非 root 用户（UID/GID `10001:10001`）有写权限（或使用 Docker 命名卷）：

```bash
mkdir -p data
chown 10001:10001 data

docker run -d \
  --name rugeo \
  -p 8080:8080 \
  -v "$(pwd)/config.toml:/app/config.toml:ro" \
  -v "$(pwd)/data:/app/data" \
  rugeo:latest
```

### 覆盖配置文件路径

可通过 `RUGEO_CONFIG` 环境变量或 `--config` 参数覆盖默认配置路径：

```bash
# 通过环境变量指定
docker run -d \
  --name rugeo \
  -p 8080:8080 \
  -e RUGEO_CONFIG=/etc/rugeo/config.toml \
  -v "$(pwd)/config.toml:/etc/rugeo/config.toml:ro" \
  -v "$(pwd)/data:/app/data" \
  rugeo:latest

# 通过命令行参数覆盖
docker run -d \
  --name rugeo \
  -p 8080:8080 \
  -v "$(pwd)/config.toml:/etc/rugeo/config.toml:ro" \
  -v "$(pwd)/data:/app/data" \
  rugeo:latest --config /etc/rugeo/config.toml
```
