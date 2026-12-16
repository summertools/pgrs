# pgrs

> 一个安全、优雅的终端 PostgreSQL / SQLite 客户端，使用 Rust 编写。  
> 连接配置与 SQL 片段全部加密保存在本地；支持鼠标 + 键盘、表数据浏览、SQL 片段、本地 AI 助手（opencode / Claude Code / Codex CLI）以及定时自动备份。

```
 pgrs   Query  Data  Backups  ● Demo SQLite · SQLite            ✦ AI  ◆ Vault
 CONNECTIONS       + │ ▶ Run  Save  ✦ AI  Clear  ⟳ Schema   F5 run · F2 AI
▌● Demo SQLite       │╭ SQL Editor · SQLite ─────────────── Ln 1, Col 1 ╮
                     ││ 1│ SELECT id, name, balance FROM users ...        │
   Objects    Saved  │╰───────────────────────────────────────────────────╯
 ▦ orders            │╭ Results · 1 result · 3 ms ─── 18 rows × 5 cols ───╮
 ▦ users             ││ # │ id │ name         │ email            │ ...    │
 ◇ active_users      │╰───────────────────────────────────────────────────╯
▌  ↑↓←→ cells  Enter detail  y/Y copy  [ ] result tabs   Row 1/18 · Col 1/5
```

支持终端尺寸：最小 56 × 15；推荐 80 × 24 及以上（布局会随宽度自动收缩；AI 抽屉在宽终端为第三栏，在窄终端为右侧覆盖面板）。

---

## 功能亮点

- **本地加密保险库**：连接配置（含数据库密码）、已保存 SQL、查询历史、备份任务全部放在一个加密文件中。密码不会以明文落盘。
- **两种数据库**：SQLite（内置捆绑 SQLite，无需系统安装）与 PostgreSQL（纯 Rust `tokio-postgres` + rustls TLS 证书校验）。
- **SQL 编辑器**：语法高亮、行号、自动缩进、撤销/重做、鼠标拖选、选区复制、水平滚动、多语句执行、错误定位到具体语句。
- **结果表格**：固定表头与行号、列宽自适应、整列横向滚动、数字右对齐、NULL / BLOB 样式、单元格复制 / 整行 TSV 复制、行详情弹窗、多结果集标签页、大结果自动截断保护。
- **表数据浏览器**：只读浏览表 / 视图，100 行分页，点击表头或在选中列按 `s` 切换升序 / 降序 / 不排序，按 `f` 输入 SQL `WHERE` 条件过滤，支持多标签页与刷新。
- **SQL 片段**：`Ctrl+S` 保存当前编辑器 SQL；左侧 `Saved` 列表按回车加载（不丢撤销历史，`Ctrl+Z` 可恢复之前的编辑器内容）；同名保存即更新；`d` 删除需确认。
- **查询历史**：最多保留最近 200 条（加密存储），`Ctrl+P → Query history` 打开，回车载入编辑器。
- **本地 AI 助手**：自动检测 `PATH` 上的 `opencode`、`claude`（Claude Code）、`codex`（Codex CLI）。支持自由提问（Ask）、解释 SQL（Explain）、优化 SQL（Optimize）、修复上次错误（Fix）；`F3` 或 `Insert SQL F3` 把回复中的 ```` ```sql ```` 代码块写回编辑器（可撤销）。
- **自动备份任务**：按「每 N 分钟 / 每天 HH:MM / 仅手动」执行，备份到指定文件夹：
  - SQLite：一致性在线备份快照（`PRAGMA integrity_check` 验证）或可移植 SQL dump（可直接用 `sqlite3 new.db < file.sql` 恢复）。
  - PostgreSQL：通过 `pg_dump` 生成 custom 归档（`.dump`）或 plain SQL（`.sql`）。
  - 原子落盘、`0600` 文件权限、保留最近 N 份、任务日志、暂停 / 恢复、立即运行。
- **优雅的交互**：鼠标点击、右键菜单、双击、滚轮、拖动选择；`Ctrl+P` 命令面板可以搜索并执行任何动作、连接、片段、表和备份任务；`F1` 内置完整快捷键帮助。

---

## 安装与运行

要求：Rust 1.88+（edition 2024），Linux / macOS 终端。

```bash
cd pgrs
cargo build --release
./target/release/pgrs
```

也可以直接调试运行 `cargo run --release --`。

### 命令行参数

| 参数 | 说明 |
| --- | --- |
| `--vault <PATH>` | 指定加密保险库文件（默认 `~/.config/pgrs/vault.pgv`，macOS 为 `~/Library/Application Support/pgrs/vault.pgv`） |
| `--no-mouse` | 不启用鼠标上报，保留终端原生鼠标选择；pgrs 内的键盘操作与点击不可用，但所有功能仍可通过键盘完成 |
| `--help` / `--version` | 帮助 / 版本 |

环境变量 `PGRS_PG_DUMP` 可指定 `pg_dump` 的完整路径（默认在 `PATH`、Homebrew libpq 与 `/usr/lib/postgresql/*/bin` 中查找）。

### 第一次使用（3 步）

1. **创建保险库**：首次启动会要求设置主密码（至少 8 位，需输入两次）。密码用于 Argon2id 派生密钥，**没有找回机制**，请存入密码管理器。
2. **添加连接**：鼠标点击左侧 `+ Add connection`（或 `F4` 聚焦侧栏后按 `a`）。
   - SQLite：填写名称，保持类型为 SQLite，填写已有数据库文件路径（支持 `~/...`）。文件必须存在，不会静默创建空库。
   - PostgreSQL：Tab 到 `TYPE`，按 `→` 或空格切换为 PostgreSQL，填写 Host / Port / Database / User / Password，选择 SSL 模式（`disable` / `prefer` / `require (verify)`）。`Ctrl+T` 可测试连接，错误会内联显示在表单底部。
   - 保存后自动连接并加载 schema。
3. **写 SQL 并按 `F5`**（或点击 `▶ Run` / `Ctrl+Enter`，取决于终端是否透传 Ctrl+Enter）。`F5` 是最可靠的执行键。

想快速体验？在项目目录生成演示 SQLite 数据库：

```bash
python3 scripts/seed_demo.py /tmp/pgrs-demo.db
# 然后在 pgrs 里新建 SQLite 连接，路径填 /tmp/pgrs-demo.db
```

---

## 快捷键速查

在程序内按 `F1` 查看完整帮助（可滚动）。`Ctrl+P` 打开命令面板，可搜索所有命令。

### 全局

| 按键 | 动作 |
| --- | --- |
| `Ctrl+P` | 命令面板（动作 / 连接 / 片段 / 表 / 备份任务） |
| `Alt+1` / `Alt+2` / `Alt+3` | 切换 Query / Data / Backups（在支持时 `Ctrl+1/2/3` 也可用；很多终端不会发送 Ctrl+数字） |
| `F1` | 帮助与快捷键 |
| `F2` | 打开 / 关闭 AI 助手抽屉 |
| `F3` | 将上一次 AI 回复里的 SQL 代码块插入编辑器（可撤销） |
| `F4` | 聚焦 / 离开左侧边栏 |
| `F5` | Query 中执行 SQL（焦点在编辑器或结果时）；Data 中刷新当前页 |
| `F6` | 刷新数据库 schema |
| `Ctrl+S` | 把编辑器 SQL 保存为片段（同名即更新） |
| `Ctrl+L` | 编辑器聚焦时清空编辑器（可 `Ctrl+Z` 撤销） |
| `Ctrl+Q` / `Ctrl+C` | 退出（有查询、AI 请求或备份在运行时先弹确认；编辑器有选区时 `Ctrl+C` 为复制） |

### 编辑器

| 按键 | 动作 |
| --- | --- |
| `Enter` | 换行并继承当前行缩进 |
| `Tab` / `Shift+Tab` | 插入 2 个空格 / 当前行减少缩进 |
| `Ctrl+Z` / `Ctrl+Y` | 撤销 / 重做（切换片段、AI 插入、清空都是独立撤销步骤） |
| `Ctrl+A` / `Ctrl+E` | 行首 / 行尾（`Home` 在缩进与首个非空白字符间切换） |
| `Ctrl+U` / `Ctrl+K` / `Ctrl+W` | 删除到行首 / 行尾 / 前一个词 |
| `Ctrl+←/→` 或 `Alt+←/→` | 按词移动；`Shift` + 方向键扩展选区 |
| `PgUp/PgDn`、`Ctrl+Home/End` | 翻页、文档首尾 |
| 鼠标点击 / 拖动 | 定位光标 / 选择文本；`Ctrl+C` 通过 OSC 52 复制选区 |
| `Esc` | 跳到结果网格（若已有结果） |

### 结果网格（Results 聚焦）

| 按键 | 动作 |
| --- | --- |
| 方向键、`PgUp/PgDn`、`Home/End`、`Ctrl+Home/End` | 移动单元格 / 翻页 / 首末列 / 首末单元格 |
| `Enter` | 打开行详情弹窗（完整字段值可逐个选择） |
| `y` / `Y` | 复制当前单元格 / 当前行（TSV） |
| `[` / `]` | 在多个结果集之间切换 |
| 直接输入任意字符、`Backspace` | 自动回到编辑器并继续编辑 SQL，无需先按 `Esc` |
| `Esc` | 回到编辑器 |
| 鼠标 | 单击选中，双击打开行详情，滚轮上下移动当前行 |

### 表数据浏览器（Data）

| 按键 | 动作 |
| --- | --- |
| `F4` → `Tab` → 方向键 → `Enter` | 在 Objects 中选择表 / 视图打开新标签页（也可直接鼠标点击左侧表名） |
| 方向键 / `h j k l`、`PgUp/PgDn`、`g/G` | 移动单元格 / 翻页 / 首末行 |
| `Enter` 或 `o` | 查看当前行详情 |
| `y` / `Y` | 复制当前单元格 / 当前行 |
| `f` 或 `/` | 编辑 `WHERE` 过滤表达式（回车或 Tab 应用，Esc 取消） |
| `s` 或点击列标题 | 升序 → 降序 → 不排序（重置到第 1 页） |
| `[` / `]` | 上一页 / 下一页 |
| `r` | 重新加载当前页（应用当前过滤与排序） |
| `Ctrl+←` / `Ctrl+→` | 切换数据标签页 |
| `Ctrl+W` | 关闭当前数据标签页（也可点击标签上的 `×`） |
| `Esc` | 返回 Query 工作区 |

> 数据浏览器是**只读**的。修改数据请在 SQL 编辑器里执行 `INSERT/UPDATE/DELETE`。
> 过滤框直接拼入 `WHERE (<你的表达式>)`；它不提供权限隔离，请只写你本来就有权限执行的查询。

### 侧栏（Sidebar 聚焦）

- `Tab` / `Shift+Tab`：在 `Connections` 区与下方列表之间切换；在下方列表按 `←` / `→` 切换 `Objects` / `Saved`。
- Connections：`↑↓` 选择 · `Enter` 连接 · `a` 新建 · `e` 编辑 · `d` 删除（确认）· `x` 断开当前连接。
- Objects：`↑↓` 选择 · `Enter` 打开表数据。
- Saved：`↑↓` 选择 · `Enter` 载入 SQL 到编辑器 · `d` 删除（确认）。
- 鼠标右键点击连接、片段、表、备份任务或数据标签页会打开对应上下文菜单。
- 鼠标滚轮在连接列表或下方列表中移动选择。

### 备份工作区（Backups 聚焦）

| 按键 | 动作 |
| --- | --- |
| `↑↓` | 选择任务 |
| `n` | 新建备份任务 |
| `e` 或 `Enter` | 编辑选中的任务（运行中的任务禁止编辑） |
| `r` | 立即运行选中的任务（即使已暂停或为手动计划） |
| `p` 或空格 | 暂停 / 恢复计划（暂停不影响手动 `r` 运行） |
| `d` 或 `Delete` | 删除任务（确认；只删除任务，不删除已生成的归档文件） |
| 鼠标 | 点击行选择，双击编辑；工具栏按钮：New / Run / Edit / Pause / Delete |

### AI 抽屉

| 按键 / 操作 | 动作 |
| --- | --- |
| `F2` | 打开（自动检测工具）并聚焦输入框 / 关闭抽屉 |
| 输入问题后 `Enter` | Ask：把问题连同当前上下文发送给选中的 AI 工具 |
| 点击 `Explain` / `Optimize` / `Fix` | 直接针对当前编辑器 SQL / 上次错误执行对应任务 |
| `↑↓`、`PgUp/PgDn`、鼠标滚轮 | 当输入框聚焦时滚动 AI 回复（手动向上滚动后流式输出不会强行拉回底部，除非回到底部） |
| `F3` 或 `Insert SQL F3` 按钮 | 将回复中最后一个 SQL 代码块替换进编辑器，焦点回到编辑器，`Ctrl+Z` 可撤销 |
| `Stop` | 取消正在运行的本地 CLI 进程 |
| `Clear` | 清空回复（运行中不可用） |
| `Esc` | 关闭抽屉并恢复之前的焦点 |

> 提示：`Ctrl+I` 与 Tab 在终端中是同一个字节，因此不使用 `Ctrl+I` 作为快捷键；请使用 `F3`。

---

## 安全模型

### 加密保险库

- 文件格式：JSON 信封 + XChaCha20-Poly1305 密文。信封只包含格式版本、KDF 参数、随机 salt 和 nonce。
- 密钥派生：Argon2id，默认 `m = 64 MiB`、`t = 3`、`p = 1`，16 字节随机 salt，输出 256 位密钥。
- 完整性：整个信封头部（格式、版本、KDF 算法与参数、salt）作为 AEAD 的 AAD；密文或任意头部字段被改动都会导致解锁失败。
- 落盘：写入同目录临时文件（`0600`）→ `fsync` → 原子重命名 → 同步目录；新建目录为 `0700`。每次保存使用全新的 24 字节 nonce。
- 内存：派生密钥使用 `zeroize::Zeroizing` 包裹，锁库 / 退出即清零；密码输入框在控件销毁时清零；`ConnectionConfig` 的密码在 `Drop` 时清零，`Debug` 输出自动脱敏。
- 解锁时若发现文件权限过宽，会尽力收紧为 `0600`。读取时限制文件大小（64 MiB）与 KDF 参数上限，防止恶意文件造成内存耗尽。
- 锁定（`Ctrl+P → Lock vault` 或点击右上角 `◆ Vault → Lock vault`）会立即关闭数据库会话、丢弃内存中的解密数据并清空编辑器，重新进入需要主密码。有备份在运行时禁止锁定，避免任务状态丢失。
- **没有后门、没有找回机制、没有云端同步**。忘记主密码 = 数据无法恢复（可以删除 `vault.pgv` 重新开始，但旧数据永久丢失）。

保险库中保存的内容：连接配置（主机 / 端口 / 库 / 用户 / 密码 / SSL 模式 / SQLite 路径）、SQL 片段、备份任务定义与最近一次运行结果、最多 200 条查询历史、上次使用的连接和 AI 工具偏好。

### 数据库连接

- **SQLite**：以读写模式打开已有文件；若文件只读则回退为只读模式并在连接成功后提示。不会使用 `CREATE` 标志静默建库；非数据库文件会被拒绝。`busy_timeout = 5s`。
- **PostgreSQL**：
  - 密码仅用于建立连接，不写入日志，不出现在进程参数中。
  - TLS 使用 rustls，信任 WebPKI 公共根证书 + 系统证书库；`prefer` / `require (verify)` 都会验证证书与主机名，**不会**在证书校验失败时静默降级为明文。连接本地无 TLS 的服务器请显式选择 `disable`。
  - 连接超时 10 秒。
- 查询结果上限：每个结果集最多 10,000 行、总文本大小上限 64 MiB；单个文本值超过 1 MiB 会被截断显示并标注，避免 `SELECT *` 或超大字段耗尽内存。超限时标题会显示 `truncated`。

### AI 助手

- pgrs 不内置任何 API Key，也不直接调用模型 API。它只调用你机器上**已经安装并登录**的本地 CLI：
  - `opencode run --agent plan --format default`（读取 stdin 提示词；`plan` 为内置只读规划代理）
  - `claude -p --output-format text --no-session-persistence --tools ""`（读取 stdin；`--tools ""` 禁用 Claude Code 的所有工具，仅做文本问答）
  - `codex exec --skip-git-repo-check --sandbox read-only --color never <prompt>`
- 子进程在全新空临时目录中运行，不经过 shell（`Command::new` 直接传参数，无命令注入面）；退出 / 取消时清理临时目录并终止子进程。
- 环境变量中会移除 `PGSERVICE`、`PGPASSWORD`、`PGSERVICEFILE`、`DATABASE_URL`、`POSTGRES_PASSWORD`、`MYSQL_PWD`，避免把数据库凭据泄漏给 AI CLI；AI 服务自身的认证变量（如 `ANTHROPIC_API_KEY`、`OPENAI_API_KEY`）保留以便 CLI 工作。
- **发送给 AI 的内容只有**：数据库引擎名、schema 摘要（表 / 视图 / 列名 / 类型）、当前编辑器 SQL、最近一次失败的错误信息、你的问题或预设任务指令。**不包含**数据库密码、连接密码、查询结果行数据或保险库内容。
- 是否发送完全由你触发：只有点击按钮、按回车或执行 Explain/Optimize/Fix 时才会启动 CLI。输出在抽屉中流式显示，ANSI 控制序列会被清理；单个回复上限 200,000 字节。

### 备份

- 归档在目标目录内以私有临时文件（`0600`，`create_new`）写入，成功后 `fsync` 并原子重命名；新建的目标文件夹权限为 `0700`。失败时删除临时文件；被强制退出遗留的、属于同一任务的过期隐藏 `.tmp` 文件（超过 5 分钟）会在下次运行该任务时清理。
- SQLite 快照使用 SQLite Online Backup API（源库以只读打开），发布前执行 `PRAGMA integrity_check`，只有返回 `ok` 才落盘。
- SQLite SQL dump：备份表结构与数据（含生成列处理、BLOB / NUL / 非法 UTF-8 文本的安全字面量、AUTOINCREMENT 序列），然后创建索引、触发器、视图；恢复时触发器不会在导入已有数据时误触发。
- PostgreSQL 使用 `pg_dump --no-password --no-owner --no-privileges`；密码只通过子进程环境变量 `PGPASSWORD` 传递（空密码不设置）；`PGSSLMODE` 映射为 `disable` / `prefer` / `verify-full`（`require (verify)` 时与 `pg_dump` 的严格校验一致）。
- 保留策略：只删除**同一任务**（由连接 slug + 任务 slug + 任务 ID 前 6 位组成的前缀）生成的、时间戳格式严格匹配的普通文件；不碰符号链接、目录、其他任务或用户自己的文件。`keep = 0` 表示全部保留。
- 定时任务只在 pgrs 进程运行期间触发；如果到点时 pgrs 没开，下次启动解锁后只补跑一次，然后重新计算下一次时间。首次运行时间按本地时区计算（每日任务在 DST 跳变缺失时刻会顺延到下一个有效日期，不会 panic）。

---

## 备份任务细节

新建任务表单字段：

| 字段 | 说明 |
| --- | --- |
| Name | 任务名（唯一，忽略大小写，最长 80 字符） |
| Connection | 使用哪个已保存连接（即使当前没有连接该数据库也可以备份） |
| Schedule | `Manual`（仅手动）/ `Every N min`（1–10080 分钟）/ `Daily`（本地时间 HH:MM，0–23 / 0–59） |
| Destination | 必须为绝对路径或以 `~/` 开头；支持自动创建（新建目录 0700）；不能是已有普通文件 |
| Format | `Snapshot`（SQLite：`.sqlite` 在线快照；PostgreSQL：`.dump` custom 归档）或 `SQL dump`（`.sql` 纯 SQL） |
| Keep last | 保留最新 N 份归档；`0` 表示不清理。默认 7 |
| State | Enabled / Paused |

生成文件名：`{连接slug}_{任务slug}_{任务ID前6位}_{YYYYMMDD-HHMMSS}[-序号].{ext}`。同一秒内多次运行自动追加 `-1`、`-2`…，并保证时间顺序。

**PostgreSQL 备份前置条件**：安装 PostgreSQL 客户端工具（`pg_dump`）。程序会依次查找 `PGRS_PG_DUMP` 环境变量、`PATH`、Homebrew libpq、`/usr/local/pgsql/bin`、`/usr/lib/postgresql/*/bin`。找不到时任务会失败并在日志 / 详情中给出明确提示，不会生成空文件。

---

## 数据与文件位置

| 路径 | 说明 |
| --- | --- |
| `~/.config/pgrs/vault.pgv` | Linux 默认保险库；macOS 位于 `~/Library/Application Support/pgrs/vault.pgv`；可用 `--vault` 覆盖 |
| 备份目标目录 | 每个任务自行指定 |
| AI 临时工作目录 | 系统临时目录下 `pgrs-ai-*`，每次调用后删除 |
| 日志 | pgrs 不写日志文件；连接错误只显示在界面中 |

重置：退出 pgrs 后删除 `vault.pgv` 会丢失全部已保存连接、片段、历史与备份任务（但不会删除已生成的备份归档，也不会删除数据库本身）。

---

## 开发与测试

```bash
cargo test                 # 单元测试 + 无头 UI/交互测试；默认跳过实时 PostgreSQL 测试
cargo build --release
```

测试覆盖（默认运行约 70+ 个用例，耗时 < 1 秒）：

- `src/vault.rs`：加解密往返、错误密码、头部 / 密文篡改、文件权限、恶意 KDF 参数、损坏文件、密码规则、Debug 脱敏。
- `src/sql.rs`：语句分割（字符串、注释、PostgreSQL dollar-quote、SQLite `CREATE TRIGGER ... BEGIN ... END`）、高亮 span 连续性。
- `src/editor.rs`：多行编辑、撤销合并与独立撤销边界、选择、Unicode 宽度光标定位、鼠标拖选、自动缩进、输入上限。
- `src/db/sqlite.rs`：建 schema、查询、多语句、DML 影响行数、触发器、错误定位、行/字节截断、分页过滤排序、只读 / 非数据库文件拒绝。
- `src/backup.rs`：快照一致性与 `integrity_check`、SQL dump 恢复到全新库（触发器 / 生成列 / NUL / 非法 UTF-8 / 序列）、保留策略、调度时间计算、临时文件清理、`pg_dump` 参数 / 环境构造。
- `src/ai.rs`：ANSI / UTF-8 跨分块清理、SQL 代码块提取、提示词内容、参数构造、伪 CLI 的流式输出 / 失败 / 取消 / 启动失败。
- `src/forms.rs` / `src/ui.rs` 等：连接表单、备份表单、片段校验、命令面板过滤、取整 / 换行工具。
- `tests/ui.rs`（9 个）：用 ratatui `TestBackend` 驱动真实 `App` 与 `ui::draw`，覆盖 80×24 / 100×30 / 140×42 三种尺寸下的所有工作区与所有弹窗渲染、点击表头 / 标签 / 单元格、双击行详情、右键菜单、命令面板、过滤 / 排序 / 分页、快捷键、真实 SQLite 备份任务与调度、锁屏设置 / 错误密码 / 解锁流程、AI 插入 SQL 与撤销。
- `tests/postgres_live.rs`（6 个，需显式启用）：真实 PostgreSQL 连接、TLS 证书校验（信任与拒绝）、类型读取、多语句 / 错误 DETAIL、10,000 行截断后连接仍可用、表浏览分页过滤、`pg_dump` 自定义归档 / SQL dump / 保留策略 / 失败清理，以及 App 级别的数据浏览与备份任务。

实时 PostgreSQL 测试（不会在普通 `cargo test` 中运行）：

```bash
PGRS_TEST_PG=1 \
PGRS_PG_DUMP=/path/to/pg_dump \
cargo test --test postgres_live -- --test-threads=1
```

TLS 测试需要让测试 PostgreSQL 使用由测试 CA 签发的证书，并通过 `SSL_CERT_FILE=/path/to/ca.crt PGRS_TEST_PG_TLS=1 PGRS_TEST_PG_TLS_HOST=localhost` 运行；`PGRS_TEST_PG_NO_CA=1` 用于验证自签名证书会被拒绝。

### 代码结构

```
src/
  main.rs       终端 raw mode / 备用屏幕 / 自定义鼠标模式、事件循环、OSC 52 剪贴板、panic 恢复
  app.rs        应用状态机、事件分发、键鼠路由、连接/查询/数据/备份/AI/弹窗逻辑
  vault.rs      加密信封、KDF、原子写入、数据模型
  db/
    mod.rs      公共结果类型、上限、查询构建、模型
    sqlite.rs   SQLite 会话、schema、执行、表数据、值格式化
    postgres.rs PostgreSQL 会话、TLS、schema、简单查询流、表数据
  backup.rs     调度计算、在线快照、SQL dump、pg_dump、保留策略、原子发布
  ai.rs         工具探测、提示词、SQL 提取、ANSI 清理、子进程流式执行与取消
  sql.rs        词法分割 / 高亮 / 标识符与字面量引用
  editor.rs     单行 Input 与多行 TextEditor（Unicode 宽度、撤销栈、选区、鼠标）
  forms.rs      表单模型与校验、命令 / 命令面板状态、确认 / 消息 / 上下文菜单模型
  text.rs       显示宽度、截断、按词换行、计数与大小格式化
  ui/           ratatui 渲染：根布局 / 头部 / 侧栏 / 状态栏、grid、query、data、backups、ai、overlays
tests/
  ui.rs              无头 App + UI 集成测试
  postgres_live.rs   可选的真实 PostgreSQL 集成测试
scripts/seed_demo.py 演示数据库生成脚本
```

设计取舍：SQL 执行使用 PostgreSQL simple query text protocol（逐条发送、流式读取、行数封顶），因此所有 PostgreSQL 类型都能直接显示，但**不支持** `COPY ... FROM STDIN` / `COPY ... TO STDOUT`、服务端游标或参数绑定 UI；同时只能有一个活动数据库会话；切换连接会关闭旧会话并清空该会话的结果与数据标签页。SQLite 与 PostgreSQL 的并发查询都会通过令牌使过期结果被丢弃，不会出现 A 查询结果覆盖 B 查询结果的问题。

---

## 已知限制

- **定时备份不是系统守护进程**：只有 pgrs 运行时才会执行；如需无人值守，请保持 pgrs 运行，或后续自行用 cron / systemd 调用（目前未提供 CLI 备份子命令）。
- **PostgreSQL 备份依赖 `pg_dump`**：程序不内置 PostgreSQL 逻辑导出实现。请安装 `postgresql-client` 或设置 `PGRS_PG_DUMP`。
- **SQLite 备份不处理虚拟表（FTS 等）的特殊 shadow table 语义**；SQL dump 对虚拟表的恢复依赖目标 SQLite 是否启用了相同模块。普通表 / 索引 / 视图 / 触发器 / 生成列 / 序列均已覆盖并有测试。
- **主密码不可修改 / 不可找回**；没有自动锁定计时器（可随时手动锁定）。pgrs 不防御同一用户权限下的内存读取或键盘记录器。
- **OSC 52 剪贴板**依赖终端支持。iTerm2、kitty、WezTerm、Alacritty、Windows Terminal 等通常支持；tmux 需要 `set -g set-clipboard on` 且终端允许剪贴板写入，否则请按住 `Shift` 用终端原生选择，或使用 `--no-mouse` 模式。
- **AI 输出质量与可用性**取决于本机 CLI 的版本与登录状态。如果 CLI 参数发生变化，以 CLI 的报错信息会显示在 AI 回复区域；`opencode`、Claude Code 已实际验证调用方式，`codex` 适配按其公开 CLI 参数编写但未经本机安装验证。
- **表数据浏览器只读**，不提供内联单元格编辑 / 新增行表单；所有写操作通过 SQL 编辑器完成（支持 `INSERT/UPDATE/DELETE`、DDL 以及显式事务）。
- 终端最小 56 × 15；更小尺寸会显示友好提示。CJK / emoji 宽度依赖 Unicode 宽度表，极端组合字符可能略有偏差。
- PostgreSQL 中每个 `SELECT` 结果最多保留 10,000 行 / 64 MiB 文本；被截断的查询在服务端仍可能继续执行完毕，但其余结果会被客户端丢弃，连接保持可用（已测试）。

---

## License

MIT © 2026 pgrs contributors
