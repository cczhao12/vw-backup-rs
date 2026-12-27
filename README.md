# vw-backup-rs

飞牛 fnOS 应用：把 Vaultwarden 密码库加密备份，带图形界面。

**这是 [vw-backup-fnos](https://github.com/cczhao12/vw-backup-fnos)（Go 版 v1.4.0）的 Rust 重写版**：功能、HTTP 接口、配置文件格式、备份包格式、界面与 FPK 打包布局全部与原版对等，可直接替换安装。
不做多余的事：不安装任何新依赖，复用 NAS 上已有的 docker / python3 / rclone（完整版），**连 openssl 和 tar 命令都不再需要**——加密与打包由 Rust 内联实现（纯 Rust crate，无 C 依赖，静态 musl 二进制）。

## 两个版本

| 版本 | appname | 内容 |
|---|---|---|
| 完整版 | `vwbackup` | 备份到 Cloudflare R2（rclone）+ 可选本地目录，失败可发 Bark 通知 |
| **Lite 版** | `vwbackup-lite` | **纯本地备份**。用 `--features lite` 编译，源码级剔除全部 Cloudflare / rclone / 网络通知逻辑，不含任何网络上传代码 |

Lite 版不是把云端功能关掉，而是编译时这些代码根本不进二进制（两套 `cloud_on.rs` / `cloud_off.rs`、两份界面 `web/index.html` / `web/index_lite.html`，靠 Cargo feature `lite` 选择）。

## 功能

- 一致性快照：调用 Vaultwarden 内置 `/vaultwarden backup`（SQLite 在线备份 API）
- 加密打包：tar.gz → AES-256-CBC（PBKDF2-HMAC-SHA256 20 万次），密文与原版 `openssl enc` 格式**字节兼容**（`Salted__` 头），旧备份包可直接用本程序恢复演练
- **定时备份**：每天 / 每周 / 每月，时间可设；改完点保存即生效
- **漏跑补偿**：到点关机/休眠/重启错过后，当天再次运行会补跑一次；当天已跑过则不重复
- **失败通知（完整版可选）**：填 Bark URL，备份失败时推送；留空不通知
- **备份密码**：界面上可直接设置/查看（至少 8 位）；修改只影响之后新建的备份
- **保留份数**：本地、云端各按「份数」设置（不再按天）
- **本地目录可配置**：除 R2 外还写一份到指定目录（例如 `/vol1/1000/backup/vw`），方便飞牛自带备份再备到百度网盘
- 图形界面：**2.0 全新「双栏信息台」界面**——左栏备份历史时间线 + 环境检查（默认折叠），右栏状态环（运行进度/成功/失败）+ 指标 + 配置表单 + 终端风运行日志；「配置」「备份密码」「环境检查」卡片可折叠并记忆状态；完整版「测试连接」只保留总览一处，结果就地显示在总览；手机端自适应
- 运行日志可一键清空（只清日志，不影响备份文件）
- 入口：走飞牛统一网关（Unix Socket，不开端口）

## 环境要求

| 依赖 | 版本（已在目标 NAS 验证） | 用途 | 哪个版本需要 |
|---|---|---|---|
| docker | 28.5.2 | `docker exec` / `docker cp` | 两版 |
| python3 | 3.11.2 | 校验快照（内置 `sqlite3` 模块） | 两版 |
| rclone | v3.67.8 | 上传/列出/清理 R2 | 仅完整版 |
| curl 或 wget | 系统自带即可 | 失败时发 Bark GET 通知（先 curl，失败再试 wget） | 仅完整版、且填了 Bark URL |

不需要：openssl、tar 命令、sqlite3、go、node、Python 第三方包。

> 与原版相比：不再 shell 出 `openssl` 做加解密（Rust `aes`+`cbc`+`pbkdf2` 内联实现，且已验证与 OpenSSL 3 双向互操作）；不再依赖 `tar` 命令（Rust `tar`+`flate2` 内联实现）。Bark 通知通过系统 `curl`/`wget` 发 GET，避免把 TLS 库（含 C/汇编）带进二进制，保持纯 Rust 静态构建。

## 安装

### 1. 下载 FPK

GitHub Releases 里有两个包（每次打 tag 自动构建）：

- `vwbackup.fpk` — 完整版
- `vwbackup-lite.fpk` — Lite 纯本地版

或从 Actions 的 artifact 取。下载后建议校验：

```bash
sha256sum -c SHA256SUMS
```

### 2. 安装

应用中心 → 右上角「手动安装」→ 选对应 `.fpk`；或：

```bash
appcenter-cli install-fpk vwbackup.fpk        # 完整版
appcenter-cli install-fpk vwbackup-lite.fpk   # Lite 版
```

两个 appname 不同，可同时装（一般装一个就行）。已装 Go 版的可直接装同 appname 的 Rust 版覆盖升级（配置目录不变）。

### 3. 从源码自己打包（可选）

需要 Rust 1.80+（开发时使用 1.101）：

```bash
git clone https://github.com/cczhao12/vw-backup-rs.git
cd vw-backup-rs

# 完整版（Linux amd64 静态二进制，musl）
rustup target add x86_64-unknown-linux-musl
cargo build --release --locked --target x86_64-unknown-linux-musl
mkdir -p app/bin && cp target/x86_64-unknown-linux-musl/release/vwbackup app/bin/vwbackup

# 打包（NAS 上已有 fnpack）
fnpack build --nosign --directory .
```

Lite 版：`cargo build --release --locked --features lite --target x86_64-unknown-linux-musl`，再按 CI 的方式改 `manifest` / `app/ui/config` 的 appname 后打包（见 `.github/workflows/build-fpk.yml`）。

本机只做开发调试也可以直接原生编译：`cargo build --release`（Windows 下请用 `VWB_LISTEN=127.0.0.1:8899` 走 TCP 调试，Unix Socket 仅 Unix 可用）。

## 数据与文件位置

应用以 `root` 运行，`TRIM_PKGVAR` 为应用自己的数据目录：

| 文件 | 完整版 | Lite 版 | 说明 |
|---|---|---|---|
| 配置 | `/var/apps/vwbackup/var/config.json` | `/var/apps/vwbackup-lite/var/config.json` | 界面保存的配置 |
| 加密口令 | `/var/apps/vwbackup/var/.backup-pass` | 同左（对应 lite 目录） | 权限 0600 |
| 默认本地备份 | `/var/apps/vwbackup/var/backups/` | 同左 | 配了「本地备份目录」则写到该目录 |
| 活动日志 | `/var/apps/vwbackup/var/activity.log` | 同左 | 界面「日志」与此相同 |
| 服务日志 | `/var/apps/vwbackup/var/service.log` | 同左 | 进程标准输出（启动失败时看这里） |
| rclone 私有配置 | `/var/apps/vwbackup/var/rclone.conf` | — | 应用自己生成，**不改** `/root/.config/rclone` |
| 网关 socket | `/var/apps/vwbackup/target/vwbackup.sock` | `/var/apps/vwbackup-lite/target/vwbackup.sock` | 供飞牛统一网关转发 |

命令行查看加密口令（**不要把它和备份包放在一起**）：

```bash
cat /var/apps/vwbackup/var/.backup-pass            # 完整版
cat /var/apps/vwbackup-lite/var/.backup-pass       # Lite 版
```

命令行手动触发一次备份（排障用，输出一行 JSON 结果）：

```bash
/var/apps/vwbackup/target/bin/vwbackup backup
```

## 首次配置

1. 完整版：在 Cloudflare 控制台创建 R2 API Token
   - R2 → Manage R2 API Tokens → Create API Token
   - 权限：Object Read & Write，限定桶 `vw-backup`
2. 打开应用（桌面图标，或浏览器访问 `http://<NAS>:5666/app/vwbackup`），在「配置」里填：
   - 容器名：`vaultwarden`
   - 容器内数据目录：`/data`（**容器内路径**，即 `docker inspect` 中 `...:/data` 冒号右边那个，不是 NAS 上的绝对路径）
   - （完整版）R2 桶名、Account ID、Access Key ID、Secret Access Key
   - 本地备份目录（可选）：例如 `/vol1/1000/backup/vw`，留空用 `/var/apps/vwbackup/var/backups`
   - 保留份数：本地 / 云端
   - 定时：启用/停用、频率（每天/每周/每月）、具体日期、时间
3. （完整版）点「测试连接」→ 保存配置 → 点「立即备份」跑一次
   Lite 版直接保存配置 → 「立即备份」
4. 备份列表里点「恢复演练」，确认条目数正确
5. 在「备份密码」里设置口令（或点「查看加密口令」抄写），**离线保存**

## 定时备份规则

| 频率 | 说明 |
|---|---|
| 每天 | 每天在设定时间执行 |
| 每周 | 可选周一~周日（1=周一 … 7=周日） |
| 每月 | 可选 1-31 号；**当月没有该日时按当月最后一天执行**（例如设 31 号，2 月按 28/29 号） |

时间格式 24 小时制 `HH:MM`。定时器是应用内置的（30 秒轮询匹配），不依赖系统 cron。漏跑补偿：当天计划时间已过且 `lastRunAt` 不在今天 → 触发一次；同一天只会触发一次（失败的早退路径不会每 30 秒重试）。

## 备份密码

- 在界面「备份密码」卡片里输入**新密码 + 确认新密码**即可设置（至少 8 位）
- 存在 `$TRIM_PKGVAR/.backup-pass`（0600），默认首次启动自动生成随机串（32 字节随机 → base64url 无填充，43 字符）
- **和 Vaultwarden 主密码无关**：主密码解锁密码库，这个密码解锁备份包
- ⚠️ 改密码**只影响之后新建的备份**；之前用旧密码加密的备份仍需要旧密码
- ⚠️ 密码丢失 = 用该密码加密的备份永久无法恢复，无找回途径

## 备份包格式

```
vw-YYYYMMDD-HHMMSS.tar.gz.enc
```

OpenSSL「Salted__」格式：`Salted__`(8 字节) + salt(8 字节) + AES-256-CBC(PKCS#7) 密文；密钥派生 `PBKDF2-HMAC-SHA256(password, salt, 200000)` 取 48 字节，前 32 字节为 key、后 16 字节为 IV。
解密：`openssl enc -d -aes-256-cbc -pbkdf2 -iter 200000 -pass file:<口令文件>` → tar.gz，内含：

```
db.sqlite3        # 一致性快照
attachments/      # 若有
sends/            # 若有
config.json       # 若有（含 admin token，故整个包必须加密）
rsa_key.pem       # 若有
rsa_key.der / rsa_key.pub.der / ...
```

## 恢复（手动）

```bash
# 1. 拿到备份包（从 R2 或本地目录 / 百度网盘等）
rclone copy r2:vw-backup/vw-XXXXXXXX-XXXXXX.tar.gz.enc /tmp/

# 2. 解密解包（口令文件直接在应用数据目录里，见上表）
mkdir -p /tmp/vw-restore
openssl enc -d -aes-256-cbc -pbkdf2 -iter 200000 -pass file:/var/apps/vwbackup/var/.backup-pass \
  -in /tmp/vw-xxx.tar.gz.enc | tar -xzf - -C /tmp/vw-restore

# 3. 停容器，删除 WAL（关键，残留 WAL 会让恢复后的库损坏）
docker stop vaultwarden
rm -f /vol1/1000/docker/compose/vaultwarden/vw-data/db.sqlite3-wal
rm -f /vol1/1000/docker/compose/vaultwarden/vw-data/db.sqlite3-shm

# 4. 覆盖
cp /tmp/vw-restore/db.sqlite3 /vol1/1000/docker/compose/vaultwarden/vw-data/
cp -r /tmp/vw-restore/attachments /vol1/1000/docker/compose/vaultwarden/vw-data/ 2>/dev/null
cp /tmp/vw-restore/config.json /vol1/1000/docker/compose/vaultwarden/vw-data/ 2>/dev/null
cp /tmp/vw-restore/rsa_key.* /vol1/1000/docker/compose/vaultwarden/vw-data/ 2>/dev/null

# 5. 启动
docker start vaultwarden
```

## 安全模型

- 备份包 **AES-256-CBC + PBKDF2-HMAC-SHA256(20 万次)**；口令存在 `$TRIM_PKGVAR/.backup-pass`（0600）；加解密在进程内完成，口令不进入任何子进程参数或环境变量
- 备份包不含明文密码（Vaultwarden 库里本身是密文）；但 `config.json` 有 admin token、`rsa_key.pem` 是私钥，所以必须加密
- 上传用应用私有 rclone 配置（0600），不改 `/root/.config/rclone`；R2 Secret 在配置接口返回时打码为 `********`
- 界面通过飞牛统一网关访问，校验管理员身份（`X-Trim-Isadmin: true|1`），默认拒绝；`VWB_LISTEN` 走 TCP 调试时缺头放行，显式 `false` 仍拒绝；`VWB_AUTH_LAX=1` 可显式放宽
- 容器内路径拼进 `sh -c` 前只接受 `^/[A-Za-z0-9_./-]+$` 且不含 `..`；快照文件名只接受 `^db_[0-9A-Za-z_.-]+\.sqlite3$`；解包拒绝含 `..` 的路径
- Lite 版**完整版才有的云端代码不编入**：`cloud_on.rs` 由 `#[cfg(not(feature = "lite"))]` 引入，`cloud_off.rs` 由 `#[cfg(feature = "lite")]` 引入；Lite 二进制里搜不到 rclone / R2 相关字符串
- 页面、接口响应一律 `Cache-Control: no-store`

已知取舍（与原版相同）：

- **`run-as: root`**：因为需要 `docker exec` / `docker cp`。root 应用不能上架官方应用中心；若需上架，可改为 `run-as: package` + `join-groups: ["docker"]`（需在目标机验证 docker 组可用）
- 不做「一键覆盖恢复」——恢复是破坏性操作，只提供演练 + 手动恢复

## 目录结构

```
Cargo.toml / Cargo.lock           Rust 工程（单二进制 crate：vwbackup）
manifest                          应用清单（version 必须三段式）
ICON.PNG / ICON_256.PNG
config/                           运行身份 / 资源声明
cmd/                              生命周期脚本（main start|stop|status）
wizard/                           安装向导（空）
app/
  bin/vwbackup                    Linux amd64 静态二进制（musl，由源码构建）
  ui/config                       网关入口配置
  ui/images/                      图标
web/
  index.html                      完整版界面
  index_lite.html                 Lite 版界面（无任何云端元素）
src/
  main.rs                         入口、环境变量、定时器与调度判定、Unix Socket/TCP 监听
  paths.rs                        $TRIM_APPDEST / $TRIM_PKGVAR / VWB_* 路径解析
  config.rs                       config.json 读写、备份口令管理
  logger.rs                       activity.log 追加/轮转/清空/尾部读取
  crypto.rs                       纯 Rust AES-256-CBC + PBKDF2（与 openssl enc 字节兼容，流式）
  archive.rs                      tar.gz 打包/解包（跳过自身、拒绝路径穿越）
  backup.rs                       外部命令封装、工具检测、docker 快照、python3 校验
  engine.rs                       RunBackup / VerifyBackup / 本地清单与清理
  web.rs                          HTTP 路由与接口（与原版 API 完全一致）
  cloud_on.rs                     完整版：R2(rclone)、Bark 通知（#[cfg(not(feature = "lite"))]）
  cloud_off.rs                    Lite 版：空实现 + 本地取文件（#[cfg(feature = "lite")]）
  app.rs / util.rs                运行态、进度、缓存与工具函数
.github/workflows/build-fpk.yml   CI：fmt/clippy/test（full+lite）→ 构建静态二进制 → 打包 FPK → tag 发版
```

### 与原版 Go 文件的对应关系

| 原版（Go） | 本仓库（Rust） |
|---|---|
| `src/main.go` | `src/main.rs` + `src/paths.rs` |
| `src/config.go` | `src/config.rs` |
| `src/logger.go` | `src/logger.rs` |
| `src/backup.go` | `src/backup.rs` + `src/crypto.rs` + `src/archive.rs` |
| `src/engine.go` | `src/engine.rs` |
| `src/web.go`、`webassets_*.go` | `src/web.rs`（`include_str!` 内嵌界面） |
| `src/cloud_on.go` / `src/cloud_off.go` | `src/cloud_on.rs` / `src/cloud_off.rs` |
| `src/web/index*.html` | `web/index*.html`（原样沿用） |
| `-tags lite` | `--features lite` |

### 与原版的行为差异（仅内部实现与提示措辞）

- 加解密不再调用 `openssl`，打包不再调用 `tar`：密文格式与归档结构不变（已做双向互操作测试）
- 解密失败提示为「解密失败: 密码错误或密文已损坏」（原版为 openssl 的 `bad decrypt` 输出）
- Bark 失败通知用系统 `curl`（失败退 `wget`）发 GET；日志不打印 Bark URL（避免把 key 写进日志）；curl/wget 都不可用时记一条 WARN
- 快照校验、docker/rclone 命令与参数、配置字段、接口字段、日志格式、错误文案与原版逐项对齐
- 解包时只还原普通文件与目录（符号链接等条目跳过；Vaultwarden 数据目录不含此类条目）
- `vwbackup backup` 单次模式输出一行 JSON 结果（原版打印 Go map 的 `%+v`）

## 开发与测试

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo clippy --all-targets --features lite -- -D warnings
cargo test                    # 完整版
cargo test --features lite    # Lite 版
```

测试覆盖：加密（RFC 向量、各长度/跨块边界往返、PKCS#7 篡改与错误口令、**与系统 openssl 双向互操作**）、tar.gz（嵌套目录、跳过输出文件自身、拒绝 `..` 穿越、空目录）、配置（默认值/夹取/原子保存、完整版平铺云端字段、Lite 不写云端字段、口令生成与校验）、日志（追加/尾部 64KB/轮转 2MB/清空）、调度（每天/每周/每月、2 月 28/29 天、漏跑补偿、当天去重、UTC 时区的 lastRunAt、非法时间）、鉴权默认拒绝、HTTP 接口全部路由与字段形状、rclone 配置模板、rclone 错误归类、rclone lsjson 解析、单飞互斥。CI 在 ubuntu 上对两种 feature 各跑一遍（含真实 `openssl` 互操作测试与 `python3` 校验）。

## 版本历史

- **2.1.0**：界面细节调整——配置卡去掉重复的「测试连接」按钮（总览保留一个，结果就地显示在总览）；「环境检查」卡片默认折叠（可展开并记忆）。
- **2.0.0**：全新「双栏信息台」界面（米白 + 靛蓝/青绿，备份历史时间线 + 状态环）；接口与备份格式不变，1.x 用户可直接覆盖升级。
- **1.4.0**：Rust 重写起点，与原版 Go vw-backup-fnos v1.4.0 功能对等（界面沿用原版）。

## 许可证

MIT
