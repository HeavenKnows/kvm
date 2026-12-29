# kvm

在同一局域网内，用一套键盘和鼠标控制 Windows 和 Mac。把鼠标推过屏幕边缘，键盘输入就跟着切到另一台电脑。按 **F12** 随时返回。

每次连接由一台**控制端**和一台**接收端**组成。键鼠接在控制端，两台电脑各自显示自己的画面。支持交换角色，不传输视频或音频。

## 下载与安装

**[v0.5.0-beta.35 预发布版](https://github.com/HeavenKnows/kvm/releases/tag/v0.5.0-beta.35)** · [校验值](https://github.com/HeavenKnows/kvm/releases/download/v0.5.0-beta.35/SHA256SUMS) · [所有版本与更新记录](https://github.com/HeavenKnows/kvm/releases)

| 平台 | 下载 | 首次启动 |
| --- | --- | --- |
| Windows x64 | [kvm.exe](https://github.com/HeavenKnows/kvm/releases/download/v0.5.0-beta.35/kvm.exe) | 放在固定目录中，双击运行。默认进入控制模式。 |
| macOS 12 及以上，Apple Silicon | [kvm-macos-arm64.dmg](https://github.com/HeavenKnows/kvm/releases/download/v0.5.0-beta.35/kvm-macos-arm64.dmg) | 打开镜像，将 `kvm.app` 拖到「应用程序」，再从那里启动。默认进入接收模式。 |

建议两端安装同一版本。早于 beta.34 的版本无法识别新版剪贴板通知，混用可能断线。

- Windows 程序未做 Authenticode 签名。Mac 公开版使用临时签名，未经 Apple 公证。请核对下载来源和 SHA-256 后再决定是否运行。
- Mac 上如提示缺少权限，在「概览」点击「授权辅助功能…」，到「系统设置 → 隐私与安全性」中为 kvm 开启辅助功能。作为控制端时也可能需要输入监控权限。
- 关闭设置窗口后，程序会在 Windows 系统托盘或 Mac 顶部菜单栏继续运行。从图标菜单可以重新打开设置或退出。

## 第一次连接

以 Windows 键鼠控制 Mac 为例。反向使用时交换两端角色，步骤相同。

1. **在 Mac 上**打开「概览」，选择「接收模式」。如果尚未监听，点击「启动接收端」。记下与 Windows 同一局域网的地址，例如 `192.168.1.20:24881`，以及配对码。
2. **在 Windows 上**选择「控制模式」，填写接收端的 `IP:端口` 和相同的配对码，点击「连接并开始共享」。
3. **在控制端**打开「屏幕布局」。灰色是本机，蓝色是远端。将蓝色屏幕拖到实际摆放的位置，松手后自动贴边。多屏时，拖动要跨入的那块蓝色屏幕。
4. 把鼠标推到两块屏幕相接的边缘即可切换。进入远端后先向内移动，再回到进入时的边缘即可返回。拖动时不会自动返回。也可以按 **F12**，部分 Mac 键盘需按 **Fn + F12**。

> 只在可信局域网使用。接收端默认监听 TCP `24881`，请将防火墙入站范围限制在可信网络内。不要将监听端口直接暴露到公网，也不要公开配对码或配置文件。

连接使用 Noise 预共享密钥握手并加密传输。首次启动生成 8 位配对码。停止接收后，可在「偏好设置 → 接收端配置」修改端口和配对码。支持 6–16 位字母或数字，不区分大小写，也兼容原有的 32 位十六进制密钥。短码更方便输入，随机长密钥更难猜测。

## 键鼠与剪贴板

### 常用快捷键

| 操作 | Windows 控制 Mac | Mac 控制 Windows |
| --- | --- | --- |
| 复制、粘贴 | 按 `Ctrl+C / V`，远端收到 `⌘C / V` | 按 `⌘C / V`，远端收到 `Ctrl+C / V` |
| 剪切、撤销、全选 | `Ctrl+X / Z / A` → `⌘X / Z / A` | `⌘X / Z / A` → `Ctrl+X / Z / A` |
| 切换应用 | `Alt+Tab` → `⌘Tab` | 可自行添加映射 |
| 切换 Mac 桌面 | `Ctrl+← / →`，需在 Mac 的「调度中心」快捷键中启用 | — |

在「偏好设置 → 快捷键映射」分别编辑两个方向的规则。首条有效规则优先，修改立即生效。未匹配的组合及同系统连接按原键传输。F12 保留给紧急返回。

Windows 控制 Mac 时，也可以在远端按 `Win+V` 粘贴。回到 Windows 后，`Win+V` 仍打开本机剪贴板历史。鼠标侧键在 Mac 上默认后退和前进，可在接收端改为原生第 4、5 键。灵敏度和滚轮速度在控制端调整。

### 跨机复制与粘贴

两端都开启「剪贴板按需同步」后，在任意一端复制，切到目标电脑，用**控制端的物理键盘**按粘贴快捷键。例如在 Mac 网页点击「复制」，回到 Windows 后按 `Ctrl+V`。

- 平时只检查剪贴板变更计数，在跨机粘贴时传输内容。网页或菜单复制的通知可能稍有延迟。
- 支持 UTF-8 文本、RGBA 图片和普通文件。单次编码后最多 **32 MiB**，最多 **16 个文件**。暂不支持文件夹、符号链接和富文本。
- 粘贴会覆盖目标系统剪贴板。文件先写入目标机临时目录下的 `kvm-clipboard`。切屏、断开或关闭共享会取消未完成的粘贴。

## 更新与排错

在「概览 → 检查更新」中确认版本后点击「下载并安装」。启动时自动检查可在「偏好设置」中关闭。应用会校验 GitHub 发布附件的 SHA-256，已验证的安装包保存在所选目录下的 `kvm-updates`。

Mac 后续建议使用应用内更新，以便复用本机签名身份。首次切换签名后可能需要重新授权。Windows 下载支持断点续传，旧版下载持续超时时，可从托盘退出后手动替换 `kvm.exe`。

| 现象 | 检查方法 |
| --- | --- |
| 连接被拒绝或配对失败 | 确认接收端正在监听，核对地址、端口、配对码和防火墙。Wi-Fi 切换后需在控制端手动更新地址。 |
| 已连接却无法跨屏 | 检查两屏公共边是否被另一块本机屏幕占用。插拔显示器后，断开连接，在受影响的电脑上点「屏幕布局 → 刷新显示器」，再重连。 |
| 切屏后自动返回或键鼠无响应 | 进入后约 3 秒未收到输入会自动返回。在「运行诊断」检查鼠标钩子活动、按键捕获与接收次数、注入失败次数，并核对 Mac 权限。 |
| 接收端重启后未恢复 | 成功连接过的控制端会每约 3 秒重试。连续 5 次连接被拒绝后停止，需手动重连。首次失败不会无限重试。 |

配置保存在 Windows 的 `%APPDATA%\kvm\settings.json` 或 Mac 的 `~/Library/Application Support/kvm/settings.json`。提交问题时，可附「运行诊断」中的最近事件。分享前请遮盖 IP 地址等个人信息。Mac 更新日志位于 `~/Library/Logs/kvm-updater.log`。

## 开发与构建

安装 [Rust stable](https://rustup.rs/)。Windows 使用 MSVC 和 Visual Studio C++ Build Tools，macOS 需要 Xcode Command Line Tools。在仓库根目录运行以下命令。

```sh
cargo test --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo build --locked --release
```

在 Apple Silicon Mac 上可一次构建两端安装包。首次配置需安装 Windows 交叉编译工具，使用前请阅读 [cargo-xwin 的许可说明](https://github.com/rust-cross/cargo-xwin)。

```sh
rustup target add aarch64-apple-darwin x86_64-pc-windows-msvc
rustup component add llvm-tools-preview
cargo install cargo-xwin --locked
./scripts/build-local.sh --public
```

公开版输出至 `dist/published/v<版本号>/`。脚本运行 macOS 测试，交叉编译 Windows 程序和测试，校验应用签名、DMG、EXE 架构及校验值。Windows 原生测试需在 Windows 上运行。

个人构建使用 `./scripts/build-local.sh`，输出至 `dist/v<版本号>/`。先运行 `bash scripts/macos-local-sign-install.sh --check` 检查本机签名身份。只有首次使用且确实没有签名身份时，才需运行同一脚本的 `--setup`，以当前用户创建本地签名证书。

[GitHub Actions 工作流](.github/workflows/build.yml) 在 Windows 和 macOS 上分别测试和构建，两个平台均通过后可从 `main` 发布预发布版。公开发布只上传 `kvm.exe`、`kvm-macos-arm64.dmg` 和 `SHA256SUMS`。
