# AGY·SWITCH

Antigravity 账号切换 + 额度监控的桌面工具。前端为单文件 HTML，后端 Rust，嵌入本地服务承载 API。

## 使用

Windows x64 可直接从 [GitHub Release](https://github.com/immortalbeating/agy-switch/releases/latest) 下载：

- [安装版](https://github.com/immortalbeating/agy-switch/releases/download/v1.3.1/agy-switch-1.3.1-windows-x64-setup.exe)：运行安装程序，按向导完成安装
- [便携版](https://github.com/immortalbeating/agy-switch/releases/download/v1.3.1/agy-switch-1.3.1-windows-x64-portable.zip)：解压后运行 `agy-switch.exe`，无需安装

当前源码版本为 **1.3.10**，变更见 [更新日志](CHANGELOG.md)。上方下载链接指向已发布的 1.3.1。

首次使用可通过「添加当前登录」收录 IDE 已有账号。浏览器 OAuth 登录需要本机私有客户端配置。账号库和偏好均保存在 `~/.agy-switch/`。实时额度查询需要 Antigravity CLI 1.5.22 或更新版本，以及官方 Antigravity 的本机登录。

- 原生窗口打开（WebView2，Win11 自带运行时），进程内嵌 `127.0.0.1` 本地服务，无浏览器
- 首次运行自动把当前 IDE 登录快照进账号库
- 本地服务优先尝试 8791-8800；整段被占用或被 Windows 保留时，自动改用系统分配的空闲端口，无需调整系统端口配置
- 桌面版通过用户目录中的进程锁和实际服务地址识别已有实例，端口变化后再次双击仍会唤醒原窗口；本地实例通信直接访问回环地址，不经过代理
- 设置中可选择浅色、深色或跟随系统主题，选择保存在本地
- 深色主题使用橙金边框标记当前账号，普通账号保留清晰灰边；浅色卡片使用白底细绿边，移除绿色铺底和光晕
- 当前账号置顶并默认展开，其他账号默认收起；切换成功后新账号展开并回到顶部。手动展开、收起的状态在自动刷新时保留。
- 非当前账号可直接拖动几何头像排序：悬停或聚焦头像查看提示，拖动时显示整张卡片预览与蓝色落点线，不再占用外侧拖动栏。也可通过账号更多菜单中的「上移 / 下移」调整。顺序保存在本地偏好中，重启后保留；切换账号只改变置顶显示，原账号回到它的偏好位置。
- 账号使用主形状与配色不同的固定几何标识，重命名后保持一致；额度表保留清晰灰底表头，正常余量使用 5 小时绿色、本周蓝色。收起卡片的摘要和底部留白进一步压缩。
- 收起卡片最多展示三项真实额度池摘要及其时间窗口，其余分组通过「+N」或「展开额度」查看；Carbon 等新增分组按接口实际返回展示，不预填不存在的额度。
- 同步时间直接显示完整年月日、时分秒，可选择复制，不再使用悬停浮层；窄窗口按需换行，不遮挡头像拖动。默认备注与邮箱相同时只显示一次邮箱。

| 操作 | 说明 |
| --- | --- |
| 添加账号 → OAuth 登录 | 打开系统浏览器授权 Google 账号后自动入库（本地回调优先使用 8792-8801，不可用时自动选择空闲端口） |
| 添加账号 → 添加当前 | 收录 IDE 正在使用的账号（凭据管理器正源），无则退回 CLI 凭据文件 |
| ⇄ 切换 | 凭据写回凭据管理器（对 IDE 真实生效）+ CLI 文件层，切换前自动快照当前登录（绝不丢号） |
| 账号更多 → 授权额度查询 | 在浏览器打开弹出终端中的链接，登录后把授权码或跳转页的完整网址粘回终端，按 Enter |
| 账号卡片 → 刷新额度 | 使用该账号的独立登录或匹配的本机当前登录运行 `agy usage --json` |
| 顶部 → 刷新全部额度 | 依次刷新可查询的账号，提示更新、跳过和失败数量 |
| 顶部更多 → 启动/关闭 Antigravity | 根据运行状态显示相应操作 |
| 顶部更多 → 重启 Antigravity | 切换后需重启 IDE 生效；可在设置中勾选"切换后自动重启" |
| 账号更多 → 重命名 | 修改账号备注（默认备注为邮箱） |
| 拖动账号头像 | 拖动整张卡片，按蓝色落点线调整非当前账号顺序；当前账号固定置顶 |
| 账号更多 → 上移 / 下移 | 精确调整顺序；聚焦头像时也可用 Alt+↑ / ↓ |
| 账号更多 → 导出凭据 | 原生"另存为"对话框，导出该账号的 oauth_creds.json |
| 添加账号 → 导入凭据 | 粘贴其他机器导出的 `oauth_creds.json` 内容 |
| ⚙ 设置 | 语言 · 主题 · **Antigravity 程序路径浏览与保存** · 切换后自动重启 · **当前账号自动刷新额度**（关/1/5/15 分钟）· **其他已授权账号**（关/6/12/24 小时）· 开机自启动 · 关闭驻留托盘 |
| 账号更多 → 删除存档 | 删除本地账号存档，保留确认步骤 |
| 双击账号名 | 重命名（同账号更多菜单） |

### 额度查询

桌面版用官方 CLI 刷新账号额度。当前系统登录仍可直接刷新。其他账号在卡片菜单选择「授权额度查询」，用 `agy acp --login` 完成一次官方登录，工具根据登录邮箱绑定对应存档。各账号复用本机安装的 `agy.exe`。官方 CLI 在 `~/.agy-switch/quota-profiles/` 管理独立登录文件，绑定信息写入存档。使用 CLI 的文件存储模式时，查询需要确认当前进程进入该模式。 [官方 ACP 登录](https://antigravity.google/docs/cli/acp/) · [官方额度命令](https://antigravity.google/docs/cli/commands/usage/)

桌面版按设置刷新，驻留托盘时继续运行。手动刷新遇到正在进行的查询会等待，已同步的结果会直接更新卡片。未授权的存档和失败的查询保留原有额度及同步时间。授权失效时可以在卡片菜单重新授权。Python 精简版只显示存档中的历史额度，实时查询使用 Windows 桌面版。

额度表保留实际返回的分组和时间窗口。每格的重置时间与百分比同行，进度条位于下方。没有对应窗口时留空，悬停数值可查看完整重置时间。

### 托盘

右下角托盘常驻图标（AGY·SWITCH）：**左键点击显示主窗口**；右键菜单可**一键切换账号**（● 当前 / ○ 其他）、显示主窗口、退出——不开窗口也能切号。

- 设置中的「开机自启动」写入系统启动项（注册表 Run 键）
- 「关闭窗口时驻留托盘」开启后，点窗口 × 只隐藏到托盘（托盘菜单退出才真正退出）
- 界面语言（中文/English）即时切换，托盘菜单文案跟随

- 窗口尺寸/位置在关闭时自动记忆，下次启动恢复
- 深浅色主题跟随设置，原生标题栏同步变色，偏好持久化于 `~/.agy-switch/prefs.json`

## 工作原理

### OAuth 客户端配置

公开源码不内置 OAuth client ID 或 client secret。使用浏览器 OAuth 登录时，将 `oauth_clients.example.json` 复制为 `oauth_clients.local.json`，填写应用获授权使用的客户端参数。额度查询由官方 CLI 处理登录和续期。

- 桌面版优先从 exe 所在目录及其有限上级目录查找私有配置，随后检查当前工作目录及其父目录；从 `src-tauri/target/debug/` 或 `release/` 运行时可以读取项目根目录的配置
- Python 版优先读取脚本所在目录的配置，随后检查当前工作目录及其父目录
- 可以通过 `AGY_OAUTH_CONFIG` 指定配置文件路径；指定后不会退回其他文件
- 完整的环境变量对可以覆盖文件配置：`AGY_ANTIGRAVITY_CLIENT_ID` / `AGY_ANTIGRAVITY_CLIENT_SECRET`，以及 `AGY_GEMINI_CLIENT_ID` / `AGY_GEMINI_CLIENT_SECRET`
- 只设置一项环境变量或留空时，该客户端不可用；程序不会把环境变量与文件中的另一项参数混用
- 配置在进程内缓存，修改后重启工具生效。`oauth_clients.local.json` 已被 Git 忽略，请勿提交或分享此文件

缺少完整配置时，浏览器 OAuth 登录会给出配置提示。

- **凭据正源（IDE）**：Antigravity 把登录凭据存在 **Windows 凭据管理器** `gemini:antigravity` 条目中（blob 为 JSON：`auth_method` / `id_token`(JWT，含邮箱) / `token`{access, refresh, expiry}）。本工具直接读写该条目——**切换对 IDE 真实生效**；收编账号时保留原始 blob（`_ide_blob`），切回时字节级还原
- **CLI 兼容层**：`~/.gemini/oauth_creds.json`（gemini CLI / 老工具使用）与 `~/.gemini/google_accounts.json` 的 `active` 字段，切换时一并写回
- 账号库保存在本机的 `~/.agy-switch/accounts.json`。桌面版写入前将上一份有效存档保存为 `accounts.json.bak`，再原子替换账号库。读取异常时显示错误并停止写入。
- **注意**：IDE 刷新 token 后会重写 keyring 且不再含 `id_token`，工具按 **refresh_token**（跨刷新稳定）把 keyring 与账号库对齐；若 IDE 与 CLI 凭据不一致，界面会显示警示
- 身份解析同时兼容外层 `id_token` 和 `token.id_token`。启动、添加当前登录及切换前的快照收录按邮箱和续期令牌关联已有账号；较旧快照不会覆盖已保存的较新登录，无法识别身份的启动快照不新建“邮箱未知”条目。备注和额度缓存随原账号保留。

## 官方 CLI 查询失败

在终端运行 `agy usage`，按官方 CLI 的提示检查版本、登录状态和使用资格。以 Gemini API key 登录的 CLI 会提示使用 Google AI Studio 查看对应的用量。[官方说明](https://antigravity.google/docs/cli/commands/usage/)

## 构建

需要 Rust 1.89 或更新版本。旧版 Python 入口的默认服务和 OAuth 回调也支持自动端口回退；显式传入 `--port` 时使用指定端口，`--port 0` 表示由系统分配。Python 备用服务使用同一个账号库，请只运行一个实例，并在使用它时退出桌面版。

构建单个程序：

```bat
cd src-tauri
cargo build --release
:: 产物 target/release/agy-switch.exe（复制到根目录即可）
```

构建 Windows NSIS 安装包需要 Tauri CLI：

```bat
cargo install tauri-cli --version "^2.0.0" --locked
cargo tauri build --bundles nsis
:: 安装包位于 src-tauri/target/release/bundle/nsis/
```

无需 Node/npm：前端是静态单文件，`tauri.conf.json` 的窗口 URL 指向进程内嵌服务。发布包还会移除本机用户名路径，并排除私有配置和构建调试文件。

### 本地验证

```bat
cd src-tauri
cargo test --locked
cargo build --release --locked
target\release\agy-switch.exe --startup-check C:\path\to\new-isolated-check-dir
```

`--startup-check` 要求一个尚不存在、父目录已存在的隔离目录。在创建窗口前关闭可见性、焦点和可聚焦状态，使用真实 WebView2 加载本地页面，完成后自动退出；不创建托盘、不读取真实账号或同步登录凭据。成功日志位于该目录下的 `.agy-switch/app.log`，包含 `STARTUP_CHECK_OK`。它验证启动链路，不代表截图或人工视觉验收。

Python 端口回归测试：`python -m unittest discover -s tests -p test_port_binding.py -v`。

额度界面回归测试：`python -m unittest discover -s tests -p test_quota_ui.py -v`（需要 Python Playwright 及其 Chromium）。测试在独立浏览器上下文中加载真实前端，用本地虚构账号响应替代接口，覆盖两组/三组、仅周额度、空白窗口、0%/小数、中英文和深浅色窄窗口；不访问真实账号库或控制系统光标。

API 错误回归测试：`python -m unittest discover -s tests -p test_api_errors.py -v`。使用隔离配置和虚构响应，覆盖账号验证、401/403 分类、官方链接校验和错误传播；不会读取真实账号或请求 Google 接口。

## 其他

- `agy_switch.py` + `start.bat` 是早期网页版（本地服务 + 浏览器），仍可用作无 WebView2 环境的备选，主开发以 Tauri 版为准
- 凭据与账号库是明文 JSON（与 IDE 自身的存储方式一致），请勿把 `~/.agy-switch/` 提交到仓库或分享给他人
- 本地构建的 exe 未签名，首次运行可能触发 SmartScreen 提示（"更多信息 → 仍要运行"）
- 公开仓库不包含账号库、OAuth 凭据、个人偏好、日志、本机截图或预编译程序；`.gitignore` 已排除这些文件及构建缓存
- 公开源码仅提供空字段的 OAuth 配置模板；实际客户端参数、用户 access_token、refresh_token 和账号登录信息都留在本机
