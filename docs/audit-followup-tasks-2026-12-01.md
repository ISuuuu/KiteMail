# KiteMail Windows 版代码审核后续修复与重构分工文档

> **基线提交**：`ea0b8a3`（`main` 分支，已合入 Wave 1 P0 止血修复）  
> **审核日期**：2026-12-01  
> **用途**：本文件记录除 Wave 1 之外的**全部剩余安全加固、协议/平台缺陷修复、性能优化与架构重构任务**。所有任务已按**文件所有权 100% 互斥**原则切分，可直接复制对应任务卡派发给其他 AI 模型在独立 Git Worktree 中并行执行（每批次最多同时运行 3 个模型）。

---

## 一、已完成基线（Wave 1，切勿重复改动）

以下修复已合入 `main`（`ea0b8a3`）并通过全量 `cargo fmt --all -- --check`、`cargo check -p kitemail --bin kitemail` 与 `cargo test --workspace`（`kitemail`: 218 passed, 1 pre-existing ignored；`kitemail-mail-core`: 519 passed）：

1. **邮件引擎 P0（`45967c0` / `5b89089`）**：
   - `worker.rs`：Graph `MarkFolderAllRead` 改为先查询未读远端 ID 再清空本地未读；`SharedTokenCache` 统一接管 Graph/IMAP 刷新锁与推拉监听；401 才失效 Token、IDLE 退避稳定 60s 后重置；`worker_loop` 补 `last_snooze_check` 防稍后提醒饿死；计量网络跳过回填补发 `BackfillHistoryBatchDone`；Graph 搜索按 `parentFolderId` 映射本地目录；7 处 IMAP UID 操作传入 `expected_uid_validity`。
   - `imap_client.rs`：`decode_rfc2231_param` 修复非 ASCII 切片 Panic；UID 操作校验 `UIDVALIDITY`；补齐主要 IMAP 命令超时与 greeting 检查；`validate_fetched_uids` 容忍他端并发删除；`move_message` 支持无 `MOVE` 能力时回退 `COPY + STORE + UID EXPUNGE`。
   - `graph_client.rs` / `smtp_client.rs` / `oauth.rs` / `pop3.rs`：OData 单引号转义；引号感知逗号分隔；纯文本邮件改 `SinglePart::plain`；修正 `SendOutcome::Uncertain` pre-DATA 误判；OAuth 回调统一 `127.0.0.1`、跳过预连接空包并 `flush + shutdown`；POP3 `PASS` 脱敏、字节读取、正确 dot-unstuff 与超时。
2. **存储与配置 P0（`a6e27bb` / `57f574b`）**：
   - `config.rs`：`atomic_write_file` 改唯一临时文件 + `sync_all()` + `MoveFileExW` 重试，移除先删目标再重命名的破坏性回退；配置文件 RMW 加进程级 `Mutex`；移除 `load_preferences_in` 隐式写回；目录统计跳过符号链接与 NTFS Junction；`is_valid_single_dir_name` 拦截 Windows 非法字符；`normalized_path_key` 处理 `\\?\UNC\`；增加 `AppPreferences::sanitize()`；导入配置重置高危确认标志并拒绝 `account.id == 0`。
   - `cache/*` & `search_query.rs` & `local.rs`：所有数据库连接先设 `busy_timeout = 5000` 再设 `journal_mode = WAL`；`user_version` 快速跳过重复迁移；补齐 `messages` 与 `global.db` 共 9 个关键索引；移除读路径 `disk_query_targets` 中的 `checkpoint()`；`AccountDb::checkpoint()` 检查 `(busy, log, checkpointed)` 并在目录迁移前校验；`delete_account_data` 失败降级 `.deleted-*` 墓碑目录；`repair_mail_index_fts`/`wake_due_snoozed`/`set_folder_all_seen`/`upsert_tag`/`ensure_account_slot`/`query_collapsed_thread_page`/消息复制事务化并维护计数；查询防 `SQLITE_MAX_EXPR_DEPTH`/`SQLITE_MAX_SQL_LENGTH`、转义 `LIKE` 通配符、`list_thread_messages` 批量查附件；附件原子写盘 + 保留设备名防护 + FAT32/exFAT `:Zone.Identifier` 降级；`local.rs` 路径/序号/Mbox 字节处理。
3. **UI 与 Win32 P0（`ea0b8a3` / `c3a7ec4`）**：
   - `webview_dark.rs`：`parse_css_color` 修复非 ASCII `#` 颜色切片 Panic。
   - `ui/gallery.rs`：`GalleryPreviewStatus::Loaded` 改存 `Arc<Image>`；网格模式跳过构建列表行；顶部网格按钮补缩略图请求；`thumbnails` 限制 128 条上限。
   - `ui/preferences/{mod.rs, extra_pages.rs}` & `ui/compose_window.rs`：标签页改 `background_executor` 异步加载/写入并同步 `app_entity.available_tags`；目录切换检查异步化；独立窗口订阅改轻量快照比对减少无效重绘。
   - `ui/print_preview.rs`：缓存净化 HTML；`msedge.exe` 加 `CREATE_NO_WINDOW`；系统打印改独立 STA 线程。
   - `webview_host.rs` / `win_idle.rs` / `main.rs` / `tray.rs` / `autostart.rs` / `app_log.rs` / `network_cost.rs` / `single_instance.rs`：Browser 崩溃重置 `ENVIRONMENT`；`GdiFlush()` 与 GDI RAII；释放 `RefCell` 再调 COM；`IsWindow` 守卫；`win_idle` 修复 1-tick 回绕；`HICON` `OnceLock` 缓存；AUMID 提前至创建窗口前注册；托盘 `WM_NULL` 与 `HWND` 同步锁；兼容 `StartupApproved\Run`；日志轮转与 Panic Hook `try_lock`；`COINIT_MULTITHREADED`；单实例按 `KITEMAIL_DATA_DIR` 隔离。
   - `app.rs` / `ui/reader.rs` / `ui/message_window.rs` / `ui/compose.rs`：`selected_message` / `MessageWindow::detail` 改 `Arc<MessageDetail>`；修复 `sync_compose_preview_webview` key 比对顺序；切写信账号重置发件身份与签名；写信预览接入底部 Toast 裁剪与弹窗隐藏；`open_link` 探测 `%LOCALAPPDATA%` Chrome 并修正 Firefox `-url` 参数。

> **遗留跨 Crate 依赖记录**：`ui/gallery.rs` 中的 `include_archive` / `include_other` 复选框仍未接入过滤，因为 `crates/mail-core/src/cache/mod.rs` 中的 `CachedAttachment` 结构体尚未暴露所属文件夹角色或路径字段（已安排在 **任务 B-2** 与 **任务 B-3** 协同解决）。

---

## 二、多模型协作铁律（派单必附）

1. **Worktree 目录规范**：若需并行，每个模型在 `E:\gitfun\hylki.wt\<分支名>` 下工作（例如 `E:\gitfun\hylki.wt\fix-sec-mail-parsers`），完成后在各自独立分支提交，最终按批次依次 `git merge --no-ff` 回 `main` 并清理 worktree。
2. **严禁越界修改**：同一批次内的并行任务文件所有权 **100% 互斥**。遇到需要改动其他任务独占文件的需求时，**停止修改未授权文件并回报阻塞**。
3. **统一编译缓存目录**：所有 `cargo` 命令前必须在 PowerShell 中设置：
   ```powershell
   $env:CARGO_TARGET_DIR = "E:\gitfun\hylki\target"
   ```
4. **Git 提交规范**：本项目（`kitemail`）允许自动提交；**提交信息一律使用中文单行双引号**：`git commit -m "..."`，严禁使用 PowerShell here-string（`@'...'@`）或换行反斜杠。
5. **验收底线**：提交前必须通过 `cargo fmt --check`、`git diff --stat` 自检以及任务卡指定的 `cargo check` / `cargo test`（不可跳过或弱化现有断言）。

---

## 三、批次 A：高优先级安全加固与平台防御（可 3 模型同时并行）

> **前提**：从当前最新 `main`（`ea0b8a3`）拉出 3 个分支并行执行，互不冲突。

### 任务 A-1：邮件内容净化、OpenPGP、回执、仿冒检测与解析器安全
* **建议分支 / Worktree**：`fix/sec-mail-parsers` / `E:\gitfun\hylki.wt\fix-sec-mail-parsers`
* **独占修改文件**：
  * `crates/mail-core/src/markup.rs`
  * `crates/mail-core/src/signature.rs`
  * `crates/mail-core/src/mime.rs`
  * `crates/mail-core/src/inline.rs`
  * `crates/mail-core/src/pgp.rs`
  * `crates/mail-core/src/receipt.rs`
  * `crates/mail-core/src/verify.rs`
  * `crates/mail-core/src/strip.rs`
  * `crates/mail-core/src/invite.rs`
  * `crates/mail-core/src/contacts_io.rs`
  * `crates/mail-core/src/link_clean.rs`
  * `crates/mail-core/src/imap_client.rs`（**仅限远程图片/CSS 剥离函数段**，约 `strip_remote_images_for_webview` / `sanitize_html_for_display_with_options` 区域，不要触碰网络协议逻辑）
* **具体任务清单**：
  1. **`markup.rs`**（`sanitize_embeddable_html` / `sanitize_tag_attributes`）：
     - 将 `/` 视为属性分隔符（修复 `<img/onerror="alert(1)">`、`<a/href="javascript:...">` 解析出 `/onerror` 绕过拦截的漏洞）；
     - 剥离 `<svg>`、`<math>`、`<link>`、`<template>`、`<noscript>`；
     - 净化或剥离 `<style>` 内容（阻断 `@import`、远程 `url(...)`、`position:fixed`，并修复 `</style >` 带空白闭合标签匹配失败与 `<script/>` 自闭合漏匹配）；
     - 修复 `style` 属性中实体解码边界（无分号数字实体、超长零填充、`&colon;`、CSS `\xx` 转义）；
     - 修复 `replace_wrapped(..., "_", "<em>", "</em>")` 在 `replace_pairs` 之后运行导致破坏 URL 中下划线的问题。
  2. **`imap_client.rs`**（远程图片与追踪防护段）：
     - `match_css_url_call` / `@import` 检测兼容非十六进制 CSS 转义（如 `u\rl(...)`、`@\import`），拦截 `image-set("https://...")` 裸字符串写法；
     - 剥离 `<link>` 标签（彻底堵住不受 CSP `default-src 'none'` 约束的 `<link rel="dns-prefetch">` 偷渡泄露）；
     - 补全剥离 `<input type="image" src=...>`、`<video poster=...>`、`<svg><feImage href=...>`；
     - 补全 `sanitize_html_for_display_with_options` 对协议相对 URL（`//...`）和 HTML 实体编码 URL 的计数/拦截。
  3. **`signature.rs`**（`sanitize_with_base`）：
     - 修复属性引号内含 `>` 导致标签提前截断的扫描缺陷；
     - 修复 `DROP_WITH_CONTENT` 遇到自闭合标签（如 `<svg/>`）吞掉后续全部签名内容；
     - `url_is_safe` 拒绝协议相对 `//evil.com`，仅允许显式安全协议（`http:`/`https:`/`mailto:`/`tel:`/`cid:`）。
  4. **`mime.rs` & `inline.rs`**：
     - 两处统一排除 `image/svg+xml`（仅允许安全位图 MIME，与 `markup.rs`/`signature.rs` 一致）；
     - 为 `extract_cid_data_uris` 和 `replace_cid_urls` 设置单张与总展开字节上限（防止同一 `cid:` 被引用数百次导致 GiB 级内存放大 OOM），且限制 `cid:` 替换仅发生在 `src` / `url()` 属性上下文中；
     - 修复 `inline::extract_data_images` 避免改写 `<pre>` / `<code>` 文本中的示例文本。
  5. **`pgp.rs`**：
     - `engine_candidate_paths`：将 Windows `Program Files` / `Program Files (x86)` 下的 `gpg.exe` 绝对路径排在相对路径检索之前；回退搜 `PATH` 时遍历 `PATH` 目录寻找 `.exe` 并排除当前工作目录，防止 CWD/PATH 劫持；
     - 入站验签安全：从 `VALIDSIG` 提取指纹，校验对应密钥 UID 邮箱与邮件 `From:` 一致且满足有效信任状态（`TRUST_NEVER` 或无关第三方密钥不得显示“签名有效”）；
     - 限制 `find_multipart_encrypted_payload` 仅匹配顶层结构（防止外部 `multipart/mixed` 夹带伪造正文/附件却展示整封“已解密 · 签名有效”横幅）；
     - `process_inbound` 传入 `--max-output 33554432`（或合理上限）并限制读取 `stdout_path` 大小，防止 OpenPGP 压缩炸弹 OOM；补全内层 MIME 解析及 `multipart/signed` 验签支持；
     - `canonicalize_crlf` / `build_signed_body` 改用纯字节处理不破坏非 UTF-8 邮件；`split_mime_parts` 保留 `Content-Disposition` / `Content-Description` / `Content-ID`；`run_gpg` 在 `try_wait` 报错时主动 kill 子进程并回收句柄；解析密钥能力位（`e`/`s`）并在 `seal_message` 内校验完整指纹；为 `gpg-tmp` 补充启动孤儿清理与所有者限定安全属性。
  6. **`receipt.rs`**：
     - `build_mdn_raw` 与 `report_fields` 对 `subject`、`from_email`、`request.to`、`original_recipient`、`message_id` 严格剥离 `\r` / `\n` 与控制字符；对非 ASCII `Subject` 做 RFC 2047 编码；改用每次随机生成的 MIME boundary。
  7. **`verify.rs`**：
     - `split_display_and_email` 改用 `trimmed.rfind('<')`（防止 `"Fake <admin@bank.com>" <phish@evil.com>` 隐藏显示名里的伪造邮箱）；
     - `parse_auth_results` 严格要求 `authserv-id` 为第 0 段第一个 token（禁止跳过无点号的前缀 token）；
     - 扫描所有 `Authentication-Results` 头和同一头内全部 `dkim=` 结果（`fail` 优先于 `pass`）；
     - `registrable()` 改进多租户公共后缀识别（避免 `*.github.io` 等互认同站）。
  8. **`strip.rs` & `invite.rs` & `contacts_io.rs` & `link_clean.rs`**：
     - `strip.rs`：`header_param` 过滤 `\r`/`\n` 防 MIME 头注入，切片改 `.get(...)`；
     - `invite.rs`：修复 `VTIMEZONE` `RRULE:BYDAY` 非 ASCII 切片 Panic（`split_at` 前先校验 `is_ascii()`），`duration_seconds` 改 `checked_mul` / `checked_add`；`reply_ics` 过滤 CR/LF；`invite::parse` 内置 `MAX_ICS` 上限；
     - `contacts_io.rs`：`export_csv` / `csv_field` 对 `=`/`+`/`-`/`@`/`\t`/`\r` 开头字段防 Excel CSV 公式注入；`parse_vcards` 补全 `\,`/`\;`/`\n`/`\\` 反转义并修正非 QP 折叠行的 `=` 处理；
     - `link_clean.rs`：`validate_web_target` 拒绝空 Host 与 `userinfo`；路径段 percent-decode 不将 `+` 转为空格；修复 Proofpoint v3 `__` 截断与百分号编码追踪参数名（如 `%75tm_source`）漏脱敏。
* **验收命令**：
  ```powershell
  $env:CARGO_TARGET_DIR = "E:\gitfun\hylki\target"
  cargo fmt --all -- --check
  cargo test -p kitemail-mail-core
  ```

---

### 任务 A-2：Windows 代理统一接入、凭据 2560B 上限、自更新器与 NSIS 提权、MCP 管道与集成安全
* **建议分支 / Worktree**：`fix/sec-net-secrets-mcp` / `E:\gitfun\hylki.wt\fix-sec-net-secrets-mcp`
* **独占修改文件**：
  * `crates/mail-core/src/proxy.rs`
  * `crates/mail-core/src/secrets.rs`
  * `crates/mail-core/src/app_lock.rs`
  * `crates/mail-core/src/at_rest.rs`
  * `crates/mail-core/src/update.rs`
  * `crates/mail-core/src/mcp.rs`
  * `crates/mail-core/src/avatar.rs`
  * `crates/mail-core/src/carddav.rs`
  * `crates/mail-core/src/cloud_nextcloud.rs`
  * `crates/mail-core/src/translate.rs`
  * `crates/mail-core/src/remote_http.rs`
  * `crates/mail-core/src/graph_client.rs`
  * `crates/mail-core/src/oauth.rs`
  * `.github/nsis/kitemail.nsi`
  *(注意：`worker.rs` 中调用 `unsubscribe_one_click_post` 走代理可在 B-1 顺带收口，此处优先把 HTTP 客户端全部经由 `proxy::agent_builder` 暴露并封装共享构建器)*
* **具体任务清单**：
  1. **`proxy.rs` + 全量 HTTP 客户端接入与 SSRF 防护**：
     - `resolve_auto_proxy` 将 `fAutoLogonIfChallenged` 设为 `FALSE`（禁止 WPAD 自动发送当前用户 NTLMv2 哈希），并为失败的 WPAD 探测增加短 TTL 负缓存（减少家用 Wi-Fi 每次请求数秒卡顿）；
     - 修复 `select_proxy` 中 `DIRECT` 优先级反转（遇到 `DIRECT` 立即短路直连），兼容空白符分隔的 WinHTTP 手动代理列表；
     - 提供共享私网/回环/链路本地 IP 检查辅助函数（阻断 `127.0.0.0/8`、`::1`、`10/8`、`172.16/12`、`192.168/16`、`169.254/16`、`fc00::/7`、`fe80::/10` 等），供头像/远程加载/开放式 HTTP 集成使用；
     - 让 `avatar.rs`、`carddav.rs`、`cloud_nextcloud.rs`、`translate.rs`、`remote_http.rs`、`graph_client.rs`、`oauth.rs` 全部通过 `proxy::agent_builder` 构造客户端；在 `graph_client.rs` 内按代理配置缓存复用共享 `ureq::Agent`（实现 HTTP Keep-Alive 与 TLS 会话复用，消除每次 API 调用重新握手）。
  2. **`secrets.rs`**：
     - Windows 凭据写入改用 `Entry::set_secret` / `get_secret`（原始 UTF-8 字节，消除 `set_password` 的 UTF-16LE 翻倍截断，读取时兼容回退 `get_password`），并在超出 `2560` 字节时支持分片或 DPAPI (`CryptProtectData`) 安全回退存储，解决企业版 Microsoft Entra ID 长 Refresh Token 报 `TooLong` 失败；
     - `write_service_bound` 成功写入 `bound_key` 后立即删除旧 `legacy_key`，并在读取回退旧键时执行端点校验证或失败关闭策略；
     - 为 `AccountSecrets` 实现脱敏 `Debug`（严禁打印明文密码）与 `Drop` 清零；`resolve_service_name_for` 在目录未创建前做词法路径规范化避免哈希漂移。
  3. **`update.rs` & `.github/nsis/kitemail.nsi`**：
     - `update.rs`：`portable_script` 不再把路径插值进 PowerShell 源码（防范 `‘`/`’` Unicode 单引号绕过），改用 `Command::env(...)` + `$env:...` 传参；`Command::new("powershell")` 改为绝对路径 `%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe`；`download_package` 流式写入临时文件并增量计算 SHA-256（消除 512 MB 整包内存缓冲）；校验 `artifact.url` 主机名必须属于预期的 GitHub Release 托管源（并建议规划离线 Ed25519 清单验签接口）；`install_installer` 传递给 NSIS `/D=` 前剥离 `\\?\` 前缀，并清理残留的 `%TEMP%\kitemail-update-*` 目录；
     - `.github/nsis/kitemail.nsi`：修复提权安装后（`$Elevated == 1`）直接在高权限令牌下写 `HKCU` 并 `Exec` 拉起 `kitemail.exe` 的问题（提权模式不应以管理员身份直接运行客户端/WebView2，可提示手动启动或经非提权 Shell/Explorer 启动）。
  4. **`mcp.rs`**：
     - `token_buf` 改用 `Vec<u64>`（或 `ptr::read_unaligned`）消除 `*const TOKEN_USER` 对齐 UB；
     - 使用重叠 I/O（`FILE_FLAG_OVERLAPPED`）或带超时轮询 + 退出事件中断机制，确保 `McpServerHandle::shutdown()` 能中止所有在途客户端读取线程并释放管道句柄，解决 UI 开关 MCP 报 `ERROR_ACCESS_DENIED`；增加单连接读/空闲超时防 16 并发占满饿死；
     - 收窄管道 DACL 权限（客户端仅授 `FILE_GENERIC_READ | FILE_GENERIC_WRITE`，移除多余 `FILE_CREATE_PIPE_INSTANCE`/`WRITE_DAC`/`WRITE_OWNER`，并补充 Medium Integrity Level SACL）；
     - 优化 `list_inbox` 重复读 `accounts.toml` 的冗余 I/O，更新过时文件头 ACL 注释。
  5. **`avatar.rs` / `carddav.rs` / `cloud_nextcloud.rs` / `translate.rs` / `app_lock.rs` / `at_rest.rs`**：
     - `avatar.rs`：`fetch_and_cache_logo` 与 `fetch_and_cache_gravatar` 强制 `.redirects(0)` 并拦截解析后的私网/回环 IP；`fetch_and_cache_gravatar` 补 `supported_raster` 图片头校验；改善 `domain_of` 对 2/3 段后缀的隐私保护；
     - `cloud_nextcloud.rs`：校验 `extract_share_url` 与配置的 Nextcloud 服务器同源；`open_local_file_with_meta` 校验 `meta.is_file()`；上传使用 `If-None-Match: *` 消除 HEAD-then-PUT 竞态；修正 `ocs_share_path` 前导斜杠；
     - `carddav.rs`：非回环主机拒绝明文 `http://` 凭据传输（除非显式允许）；修复 `find_open_tag` 注释/CDATA 误判、`addressbook-home-set` 基准 URL 解析与仅查首个通讯录的限制；
     - `translate.rs`：非回环主机拒绝明文 `http://` 传输 API Key；
     - `app_lock.rs`：限制 `verify_passcode` 最大迭代次数（如 `<= 2_000_000`）防 DoS；循环外预计算 `Sha256` inner/outer midstate 将解锁哈希提速约 2 倍；锁定状态同步写入凭据管理器（或启动时若存在口令即要求解锁）防删本地 `app_lock.state` 绕过重启锁屏；
     - `at_rest.rs`：先检查 `is_sqlcipher_available()` 再生成写入密钥，复用 `secrets.rs` 命名空间，并使用易失性清零避免编译器死存储消除。
* **验收命令**：
  ```powershell
  $env:CARGO_TARGET_DIR = "E:\gitfun\hylki\target"
  cargo fmt --all -- --check
  cargo test -p kitemail-mail-core
  ```

---

### 任务 A-3：WebView2 脚本安全与去重、联系人/侧边栏/消息列表热路径清理
* **建议分支 / Worktree**：`fix/sec-webview-ui-misc` / `E:\gitfun\hylki.wt\fix-sec-webview-ui-misc`
* **独占修改文件**：
  * `crates/app/src/reader_thread_doc.rs`
  * `crates/app/src/reader_thread.js`
  * `crates/app/src/thread_scroll.js`
  * `crates/app/src/ui/contacts.rs`
  * `crates/app/src/ui/sidebar.rs`
  * `crates/app/src/ui/message_list.rs`
* **具体任务清单**：
  1. **`reader_thread.js` & `thread_scroll.js` & `reader_thread_doc.rs`**：
     - `sizeFrame` 限制 iframe 最大展开高度上限（如 `65536px`，超限开启内部滚动），防止恶意邮件 `<div style="height:5000000px">` 撑爆 WebView2 合成器内存；
     - 桥接脚本操作未受信任的 `frame.contentDocument` 时，统一通过 `Document.prototype.querySelector.call(doc, ...)` / `createElement.call` / `Element.prototype.closest.call` 等原型方法访问，防御 `<img name="querySelector">` 等 DOM Clobbering 攻击；
     - `reader_thread_doc.rs` 兜底剥离 `<link>` 标签并尽量复用公共 JS 逻辑减少 `reader_thread.js` 与 `thread_scroll.js` 重复代码；
     - 校验 `reader_thread_doc.rs` 内如存在远程图片/文本拦截或 CSS 边界规则，保持与后端净化策略一致。
  2. **`ui/contacts.rs`**：
     - 消除每帧深克隆整个 `Vec<KnownContact>` 用于导出下拉闭包（改为 `on_click` 内按需读取）；
     - 缓存 `all_groups()` 结果避免每帧调用两次 O(N·G²) 去重排序，缓存搜索匹配结果；
     - 联系人列表刷新时根据稳定标识（ID / 邮箱）保留当前选中项，不再每次硬重置 `selected = 0`。
  3. **`ui/sidebar.rs`**：
     - 修复 `sidebar.rs` 菜单项 `on_click` 与 `DropdownMenu::on_open_change(false)` 双重调用 `set_reader_popup_open(false)` 导致的引用计数错乱/WebView 闪现；
     - 清理写新邮件模板拆分下拉菜单忽略点击模板名的硬编码占位问题（或明确对齐状态）。
  4. **`ui/message_list.rs`**：
     - 清理 `render()` 内每次重绘重复构造 `HashSet`/`HashMap` 去重表、反复排序/分组与多余字符串克隆的开销（先在当前组件边界内预计算或精简热路径，全面 `uniform_list` 虚拟化放在任务 C-1）。
* **验收命令**：
  ```powershell
  $env:CARGO_TARGET_DIR = "E:\gitfun\hylki\target"
  cargo fmt --all -- --check
  cargo check -p kitemail --bin kitemail
  cargo test -p kitemail
  ```

### 批次 A 合并收尾
批次 A 的 3 个分支均提交后，在主仓库 `E:\gitfun\hylki`（`main`）依次执行：
```powershell
git merge --no-ff fix/sec-mail-parsers -m "merge: 合入邮件解析、OpenPGP、回执与仿冒检测安全加固"
git merge --no-ff fix/sec-net-secrets-mcp -m "merge: 合入 Windows 代理、凭据、更新器、MCP 及集成安全加固"
git merge --no-ff fix/sec-webview-ui-misc -m "merge: 合入 WebView 脚本安全及联系人/侧边栏/列表热路径修复"
$env:CARGO_TARGET_DIR = "E:\gitfun\hylki\target"
cargo fmt --all -- --check
cargo check -p kitemail --bin kitemail
cargo test --workspace
```
确认全部通过后移除 3 个 worktree 与分支，再进入 **批次 B**。

---

## 四、批次 B：异步引擎解耦、进程级存储屏障与 UI 乱序防护（批次 A 合入后 3 模型并行）

> **前提**：必须基于**合入批次 A 后的最新 `main`** 创建 worktree，内部文件同样 100% 互斥。

### 任务 B-1：邮件引擎非阻塞化与 `worker` / `imap_client` 解耦
* **建议分支 / Worktree**：`refactor/worker-imap` / `E:\gitfun\hylki.wt\refactor-worker-imap`
* **独占修改文件**：
  * `crates/mail-core/src/worker.rs`（可拆分为 `crates/mail-core/src/worker/` 子模块）
  * `crates/mail-core/src/imap_client.rs`（可拆分为 `crates/mail-core/src/imap_client/` 子模块）
  * `crates/mail-core/src/html_sanitize.rs`（新建）
  * `crates/mail-core/src/lib.rs`（仅新增模块导出与向后兼容调整）
* **具体任务清单**：
  1. **剥离 HTML 净化模块**：将 `imap_client.rs` 中约 1,500 行 HTML/CSS 净化、追踪参数剥离与 `html_to_readable_text` 抽至 `html_sanitize.rs`，并在 `imap_client.rs` 通过 `pub use crate::html_sanitize::*;` 保持外部 API 零破坏。
  2. **彻底解除 `worker_loop` 串行阻塞**：
     - 将 `StartMicrosoftOAuth`（最长阻塞 180s）、`deliver_due_outbox_tick` 投递、Immediate Send、`SearchServer`、`MarkFolderAllRead`、`EmptyFolder`、`UnsubscribeOneClick`（顺带让其接入 `proxy::agent_builder`）、批量 Move/Delete/Archive/Undo、`StripAttachment`、`LoadOlderMessages`、`VerifyAccount`、`RunFilterRules` 移出 `worker_loop` 串行等待，改异步并发/分槽派发（保留操作串行性要求的账号/发件箱队列即可）；
     - 分离外部 `MailWorkerHandle` 持有端与内部唤醒信号端（引入退出通知通道/Token + `TaskTracker`/`JoinSet`），解决 `MailWorkerHandle` Drop 时因内部持有 `req_tx` 克隆导致后台线程永不退出的泄漏；
     - `BackgroundJob::run` 禁止跨异步 `.await` 持有 `tokio::sync::Mutex<Option<CacheStore>>`；
     - 将异步线程上的同步 `rusqlite`/`std::fs`/`keyring` 繁重调用迁移至 `spawn_blocking`（或专用读写执行器），避免饿死 2 线程 Tokio 池；替换无界通道为有界通道与 `tokio::select!`；
     - 修复 Graph `remote_id_uid` 32 位哈希碰撞与过滤水位线（`select_filter_candidates`）在 Graph 账号/IMAP `UIDVALIDITY` 变更时漏跑规则的缺陷；为 `TcpStream` 补全 TCP Keepalive（`SO_KEEPALIVE`）防止 Windows 休眠半开连接僵死。
  3. **大枚举瘦身**：将 `worker.rs`（~616B）与 `lib.rs`（~264B）中的大型枚举变体用 `Box<...>` 包装（确认对应模式匹配同步更新且不破坏 `crates/app`，若改动 `lib.rs` 公共签名前先检查是否影响 `crates/app`——如影响 UI 匹配，可将 `lib.rs` 公共枚举变更延后至 C 阶段或单独处理）。
* **验收命令**：
  ```powershell
  $env:CARGO_TARGET_DIR = "E:\gitfun\hylki\target"
  cargo fmt --all -- --check
  cargo check --workspace
  cargo test --workspace
  ```

---

### 任务 B-2：SQLite 进程级存储屏障（`StorageGate`）与 `CachedAttachment` 文件夹作用域补全
* **建议分支 / Worktree**：`refactor/storage-barrier` / `E:\gitfun\hylki.wt\refactor-storage-barrier`
* **独占修改文件**：
  * `crates/mail-core/src/cache/mod.rs`
  * `crates/mail-core/src/cache/account_db.rs`
  * `crates/mail-core/src/cache/global_db.rs`
  * `crates/mail-core/src/cache/migrate.rs`
  * `crates/mail-core/src/cache/tests.rs`
  * `crates/mail-core/src/cache/merge.rs`
* **具体任务清单**：
  1. **实现进程级存储屏障 / 协调器（`StorageGate` / `StorageCoordinator`）**：
     - 统一协调 `worker_loop`、`async_cache`、`BackgroundTasks`、`MailWorkerHandle::read_cache`、`McpServerHandle` 以及 `carddav.rs` 等跨处 SQLite 访问；
     - 提供只读/读写租约守卫与独占维护屏障（`acquire_exclusive_maintenance()`），在执行 `ChangeMailDataDir` 迁移与 `delete_account_data` 前等待或阻断其他句柄重开旧目录，从根本上解决 Windows 共享冲突与 WAL 未落盘风险。
  2. **修复剩余 SQLite 性能与一致性问题**：
     - 修复 `search_all_folders` / `query_search_candidates` 缺 SQL `LIMIT` 导致全表加载到内存的问题；
     - 改进 `scan_contact_rows` 全表扫描与 `query_collapsed_thread_page` 仅 1 槽位缓存的问题；
     - 改进 `export_message_attachments` 逐附件流式复制而非整封邮件所有附件同时读入 `Vec<Vec<u8>>`；
     - `commit_folder_headers_step` 改用 `prepare_cached` + `RETURNING`；`import_user_contacts` 包进单事务；
     - `prune_expired_downloads_step` 在 `body_loaded == 0` 且保留 `index_text` 时不要误删 `messages_index_fts` 行；
     - `clear_message_bodies` 避免在主锁下强跑阻塞性 `VACUUM` 导致 `SQLITE_BUSY` 失败；
     - 解除只读 `&self` 误开 RW 写的 API（如 `store_index_text` / `set_folder_remote_cursor` / `delete_attachment_and_update_uid`）权限错位。
  3. **为画廊作用域过滤补全字段（解除任务 B-3 的跨 Crate 阻塞）**：
     - 在 `cache::CachedAttachment`（`crates/mail-core/src/cache/mod.rs:107`）增加 `#[serde(default)] pub folder_path: String` 与 `#[serde(default)] pub folder_role: Option<String>`（或类似向后兼容字段，并在 `account_db.rs` `list_cached_attachments` JOIN `folders` 表填充）；注意检查 `crates/app` 与 `crates/mail-core` 内构造 `CachedAttachment` 的单测字面量（若需改 `crates/app` 单测，请保留 `..Default::default()` 或让 `CachedAttachment` 字段仅内部/在 B-3 接线）。**注意：因为 B-1/B-3 并行，若增加 `pub` 字段会导致外部构造结构体编译报错，建议在 `CachedAttachment` 上派生 `Default` 且只新增方法或仅当确认 `crates/app` 无直接结构体字面量构造时才直接加字段；先 `rg "CachedAttachment \{" crates/` 核实！**
* **验收命令**：
  ```powershell
  $env:CARGO_TARGET_DIR = "E:\gitfun\hylki\target"
  cargo fmt --all -- --check
  cargo test -p kitemail-mail-core
  ```

---

### 任务 B-3：UI 异步乱序防护、独立窗口完善、阻塞 I/O 收口与 `HylkiApp::new` 收敛
* **建议分支 / Worktree**：`refactor/ui-request-id` / `E:\gitfun\hylki.wt\refactor-ui-request-id`
* **独占修改文件**：
  * `crates/app/src/app.rs`
  * `crates/app/src/ui/message_window.rs`
  * `crates/app/src/ui/avatar.rs`
  * `crates/app/src/ui/reader.rs`
  * `crates/app/src/ui/compose.rs`
  * `crates/app/src/ui/gallery.rs`
  * `crates/app/src/ui/accounts.rs`
  * `crates/app/src/ui/preferences/mod.rs`
* **具体任务清单**：
  1. **消除异步回调乱序覆盖**：
     - 为列表分页（`MessagesPageLoaded`）、全局搜索（`AllFoldersSearchLoaded`）、统一视图（`UnifiedViewLoaded`）与联系人搜索（`KnownContactsLoaded`）引入单调递增的请求世代号/参数快照校验（结合 `folder_id` / `query` / 排序 / 筛选签名），丢弃过期的慢响应；
     - 联系人搜索输入加 150ms 防抖。
  2. **彻底收口主线程残留同步磁盘/DB I/O**：
     - `try_load_cached_detail()`（`app.rs:5785` 多处调用）、文件选择器回调后的 `std::fs::read_to_string`/`write`/`parse_vcards`/`import_avatar_file_in`（`app.rs`、`preferences/mod.rs`、`accounts.rs` 等）、`ui/avatar.rs` 渲染期 `load_local_avatar_image` `stat/read`、`ui/compose.rs` 渲染期 `std::fs::metadata` 附件大小计算、`preferences/mod.rs` 渲染期 `autostart::is_autostart_enabled()`、`save_preferences_in` 10+ 处直调，全部迁移至后台任务或序列化异步落盘通道，并统一全量 `mutate_preferences` 出口；
     - 替换 `app.rs:2449` 脆弱的布尔 diff + `reader_dropdown_open` 引用计数为显式 `HashSet<PopupOcclusionSource>`，保证开关幂等。
  3. **独立读信窗口与头像/日程交互补齐**：
     - `MessageWindow`：补齐 `Ctrl+W`（关闭）、`Ctrl+=/Ctrl+-/Ctrl+0`（缩放）、`Ctrl+R`/`Ctrl+Shift+R`（回复）快捷键；监听同步主窗口星标/已读/移动/删除状态；关闭窗口前显式从 `popout_message_windows` 注销；清理死字段 `print_preview` 或正式接入打印预览并展示错误 Toast；
     - `ui/avatar.rs`：后台抓头像写入缓存后，通过轻量异步唤醒信号触发防抖 `cx.notify()`，解决头像长期卡在首字母的问题；
     - 收敛 `HylkiApp::new` 中 `demo_mode` 与正式模式约 600 行重复结构体初始化；
     - 解决 `invite::reply_ics` 按钮（`app.rs`、`reader.rs`）丢弃回复的问题（接入实际发信或清晰提示/禁用态）；
     - 锁屏安全补强：后台异步打开 `SettingsWindow` / `MessageWindow` / `ComposeWindow` 的回调内再次校验 `app.app_locked`，防止自动锁屏后窗口延迟弹出在锁屏之上。
* **验收命令**：
  ```powershell
  $env:CARGO_TARGET_DIR = "E:\gitfun\hylki\target"
  cargo fmt --all -- --check
  cargo check -p kitemail --bin kitemail
  cargo test -p kitemail
  ```

---

## 五、批次 C：中长期架构减债与体验跃升（批次 B 合入后执行）

> 此阶段涉及大规模文件拆分或跨文件公共组件抽取，建议每次只开 1–3 个独立域分支逐批合入。

### 任务 C-1：三大列表虚拟化与高频功耗优化
* **目标文件**：`crates/app/src/ui/{message_list.rs, gallery.rs, contacts.rs}`、`crates/app/src/app.rs`、`crates/mail-core/src/imap_client.rs`、`crates/mail-core/src/worker.rs`
* **内容**：
  1. `message_list.rs`、`gallery.rs`、`contacts.rs` 全面迁至 GPUI `uniform_list`（数据变更时预构建扁平视图模型，不在 `render()` 做筛选/排序/日期分组）；同时将任务 B-2 暴露的文件夹作用域字段接入 `gallery.rs` 的 `include_archive` / `include_other` 过滤；
  2. 移除 `app.rs` 80ms（12.5 Hz）常驻轮询托盘与窗口最小化状态的定时器，改事件/消息驱动唤醒，降低笔记本待机功耗；
  3. 在 `imap_client.rs` 与 `worker.rs` 中引入短生命周期可复用 IMAP 会话（特别是过滤规则批量扫描、黑名单清扫、批量标记），避免每封邮件新建 TCP+TLS+LOGIN 触发服务商限流。

### 任务 C-2：巨型 UI 单文件域拆分与阅读器去重
* **目标文件**：`crates/app/src/app.rs`（约 20,000 行）、`crates/app/src/ui/preferences/*`（约 15,700 行）、`crates/app/src/ui/{reader.rs, message_window.rs}`、`crates/app/src/ui/accounts.rs`
* **内容**：
  1. 将 `app.rs` 按域拆分为 `crates/app/src/app/{mod.rs, state.rs, worker_events.rs, compose_actions.rs, reader_actions.rs, list_actions.rs, layout_actions.rs}`，233 个扁平字段收归子结构体（`ComposeSession` / `ReaderSession` / `ListSession` / `AppLockSession` / `ToastHub` / `WebViewCoordinator`）；
  2. 将 `preferences/` 拆分为按 Tab 独立的状态与视图模块，解除 `SettingsWindow` 常驻 100+ 表单字段及 `accounts.rs` 与设置窗口的紧耦合；
  3. 抽取 `crates/app/src/ui/reader_shared.rs`，合并 `reader.rs` 与 `message_window.rs` 中重复的 `CachedReaderBody` 管线、查找栏（支持 Unicode 大小写不敏感匹配）、工具栏菜单、仿冒/回执卡片及 `WebViewController`。

### 任务 C-3：核心公共设施收敛、未接线模块处置与 Clippy 清理
* **目标文件**：`crates/mail-core/src/{markup.rs, signature.rs, imap_client.rs, carddav.rs, contacts_io.rs, pop3.rs, jmap.rs, at_rest.rs, config.rs}`、`crates/app/src/{main.rs, tray.rs, single_instance.rs, win_idle.rs, sound.rs}`
* **内容**：
  1. 将 4 套手写 HTML 扫描/净化器收敛至基于 `html5ever`/`ammonia` 的单套 HTML5 解析器实现；合并 2 套 vCard 解析器与 3 套 Windows 文件名清理器；
  2. 清理 `main.rs`、`tray.rs`、`single_instance.rs`、`win_idle.rs`、`sound.rs` 中重复手写的 `extern "system"` 与 `#[repr(C)]` Win32 声明，统一使用已引入的 `windows` crate；
  3. 明确评估并处置长期未接线的 `pub mod` 模块（`pop3.rs`、`jmap.rs`、`at_rest.rs`、`local.rs`）：要么完成产品接线与集成测试，要么加上功能门控/内部注释避免误用；清理 `config.rs` 中冗余历史字段（如 `encrypt_stored_mail`、旧 `sidebar_hidden_folders` 及过时 Linux/Hylki 注释）；
  4. 清零 `cargo clippy --workspace` 当前约 130+ 条可自动/半自动修复的风格与性能告警。

---

## 六、可直接复制给其他模型的标准派单提示词模板

```text
请严格按照 E:\gitfun\hylki\docs\audit-followup-tasks-2026-12-01.md 中的【任务 X-Y】执行改造。

强约束：
1. 在 E:\gitfun\hylki.wt\<对应分支目录> 新建并切换到对应 git worktree 分支（基于当前 main），不要在主目录 E:\gitfun\hylki 直接改代码。
2. 仅允许修改【任务 X-Y】“独占修改文件”清单列出的文件；若发现必须改动清单外文件才能完成某项子任务，立即停下汇报该阻塞项，不要越界修改。
3. 运行任何 cargo 命令前必须设置 `$env:CARGO_TARGET_DIR = "E:\gitfun\hylki\target"`。
4. 改动尽量外科手术式精准，保留无关注释与既有行为，关键安全/边界修复必须补充单元测试。
5. 提交前必须完成 `git diff --stat` 自检、`cargo fmt --check` 以及任务卡规定的全部 `cargo check` / `cargo test`，确认全部通过后使用单行双引号中文 commit message（`git commit -m "..."`）提交到当前分支，并汇报改了哪些文件、commit SHA 与完整测试结果。
```
