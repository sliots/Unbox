<div align="center">

![Unbox Logo](appicon/package-box.png)

# Unbox

<h3><i>Double-Click to Extract, Fluent & Native</i></h3>

**面向 Windows 11 的复制对话框风格 · 双击即解压代理（Rust 重写版）**

<p>
  <a href="https://github.com/sliots/Unbox/releases">
    <img src="https://img.shields.io/badge/Version-v2.0.16-00C853?style=for-the-badge&logo=github&labelColor=000000" alt="Release">
  </a>
  <img src="https://img.shields.io/badge/Platform-Windows_11_%7C_10-0078D4?style=for-the-badge&logo=windows&labelColor=000000" alt="Platform">
  <img src="https://img.shields.io/badge/Core-Rust_%7C_Slint-B7410E?style=for-the-badge&logo=rust&labelColor=000000" alt="Core">
  <a href="https://github.com/mcmilk/7-Zip-zstd">
    <img src="https://img.shields.io/badge/Engine-7--Zip_ZS_26.05-FF8C00?style=for-the-badge&labelColor=000000" alt="Engine">
  </a>
  <a href="LICENSE">
    <img src="https://img.shields.io/badge/License-MIT-3DA639?style=for-the-badge&logo=opensourceinitiative&labelColor=000000" alt="License">
  </a>
</p>

<img src="assets/banner.png" width="900" alt="Unbox Preview">

</div>

---

## 💡 为什么需要 Unbox

在 Windows 上解压，总要在右键二级菜单里找“解压到当前文件夹”，一不小心上千个文件就铺满了下载目录；传统解压软件常驻后台、弹广告、弹向导。

**Unbox 的回答：双击即可，解完即走。** 它像 macOS 的 Archive Utility 一样自然，外观则贴近 Windows 11 自带的文件复制对话框。

## ✨ 2.0：Rust 完全重写

| | 1.x | 2.0 |
|:--|:--|:--|
| 外壳 | WPF / .NET 10（需安装桌面运行时） | **Rust + Slint**（Skia 渲染），`unbox.exe` 自带 VC++ 运行库，无需额外安装 |
| 解压核心 | 独立 C++ `UnzipWorker.exe` | 同一个 `unbox.exe --worker` 子进程，仍隔离加载 7z.dll，并由任务对象托管 |
| 文件关联 | PowerShell 脚本 + `安装与卸载.cmd` | `unbox register / unregister / status`，图标内嵌在 exe 中；右键菜单只加一个**折叠的“Unbox”子菜单**——压缩包上：解压 / 解压到当前文件夹 / 选择要解压的文件… / 测试压缩包 / 压缩为 ZIP / 压缩为 7Z / 压缩… / Unbox 设置；其他文件和文件夹上：压缩为 ZIP / 压缩为 7Z / 压缩… / Unbox 设置（Windows 11 在“显示更多选项”里） |
| 压缩 | — | 右键“压缩为 ZIP / 7Z”，同时选中的多个文件和文件夹压成一个包（单项以它的名字命名，多项以所在文件夹命名，重名自动加 ` (2)`），进度显示在同一个窗口里；先写临时文件，完成后才改名，取消或失败不留半成品。右键“**压缩…**”可选格式、压缩级别（仅存储 / 快速 / 标准 / 最高）、**密码**（ZIP 用 AES-256，7Z 可同时加密文件名）、**分卷**（100 MB / 700 MB / 1 GB / 4 GB），或**添加到已有的 ZIP / 7Z**（同名文件被替换，新版本写完才替换原包）；下次打开会沿用上次选的格式、级别和分卷（密码不保存）；命令行 `unbox compress` |
| 只解一部分 | — | 右键“选择要解压的文件…”或**按住 Shift 双击**，先以目录树列出内容（大小、勾选框，文件夹可整体勾选），只解压勾选的文件；只解了一部分时不会把压缩包移入回收站（命令行 `--only <文字>`） |
| 多个压缩包 | 每个一个窗口 | 一次打开多个（多选后回车或右键解压，或解压途中再双击一个）时**在同一个窗口里依次解压**，显示“2/5”；窗口底部的“接下来还有 N 个”可展开队列，把某个提到下一个或移出队列；标题栏的关闭按钮会放弃整个队列 |
| 分发 | 手动下载便携包 | GitHub Actions 自动构建、测试、发布；**支持 Scoop 安装** |
| 进度 | — | 解分卷时显示“分卷 3/7”，解内层压缩包时显示“第 2 层”；速度按 2 秒窗口平均，曲线不再来回摆动；剩余时间平稳倒数，按“45 秒 / 2 分 10 秒 / 21 分钟”分档显示 |
| 性能 | — | `.tar.gz` / `.tgz` / `.tar.zst` 等**一遍解完**，中间的 tar 只在内存里流过、不写磁盘；“来自网络”标记多线程写入；写完的文件交给后台线程关闭（杀毒软件在关闭时扫描，小文件很多时不再卡住解压）；回收前不再把解出的文件重读一遍；大文件预先分配磁盘空间，小文件写入合并，同一目录下的文件不再重复校验父目录；按 CPU 核数多线程解码 |
| 套娃压缩包 | — | 解出来只有一个文件且按内容判断是压缩包（不看后缀名，跳过 docx / apk 等文档与安装包）时继续解开，最多 4 层；内层压缩包与源包同等对待：默认保留在解压结果里，勾选“移入回收站”时一并回收 |
| 分卷 | — | `.7z.001` / `.zip.001` 等编号分卷**直接跨卷读取**，不再先拼出一份完整副本；打开任意一卷（`.002`、`.part3.rar`、`.z01`、`.r00`）都会从首卷开始；缺卷时直接指出缺的是哪一卷；勾选“移入回收站”时回收全部分卷 |
| 测试 | — | 右键“**测试压缩包**”：逐个解码校验所有文件但不写入磁盘，报告是否完好、哪些文件有误（命令行 `unbox test`） |
| 命令行 | — | `unbox extract <压缩包>` 无窗口解压（同一条校验与提交路径） |
| 密码 | 手动输入 | **先自动尝试**压缩包名、**密码本**里用过的密码（按成功次数排序）、逐级向上每一层文件夹名及其按空格拆出的词，猜中直接解压；手动输入且解压成功的密码自动记入密码本（按当前 Windows 用户加密保存；右键“Unbox 设置 › **管理密码本…**”可查看、添加、删除、清空，命令行 `unbox passwords`）；都不对再询问，输错可重试；手动输入的密码会在多个文件上验证，个别文件损坏不会被误判成密码错误，连错 3 次且都像数据损坏时会提示压缩包可能已损坏；内层压缩包要密码时可以选“保留，不解这一层”，外层内容照常交付 |
| 出错时 | 只显示错误 | 完整显示错误说明，可**复制详情**；压缩包损坏（CRC / 数据错误、`.tar.gz` 尾部截断）时可以**保留已解出的文件**，数据有误的文件会被点名，源压缩包始终保留（命令行 `--salvage`）；空间不足时写明需要多少、可用多少，并可**换个位置解压** |

### 界面

- **与 1.x 一致的外观**：按 1.x WPF 窗口 1:1 还原——自绘 30 px 标题栏（时钟图标、标题、最小化 / 关闭）、1 px 边框、12 px 进度条、92 px 吞吐面积图与三行详细信息，浅色 / 深色配色与 1.x 相同。
- **Skia 渲染**：文字与图形抗锯齿清晰，使用 CPU 光栅化，不依赖显卡驱动，虚拟机与远程桌面同样可用。
- **小任务不弹窗**：与资源管理器的复制对话框一样，解压超过 1 秒才显示窗口；需要输入密码、选择编码或出错时立即显示。成功完成后窗口立即关闭。
- **默认静音**：完成时不播放提示音。
- **右键菜单里改设置**：压缩包右键 → Unbox → Unbox 设置，可直接开关“完成时播放提示音”“解压成功后把压缩包移入回收站”“解压完成后打开文件夹”“自动解开套娃压缩包”“记住成功使用的密码”，菜单上显示当前是“开”还是“关”；“管理密码本…”打开密码本窗口。命令行等价于 `unbox settings toggle <名称>`，不再需要手改 JSON。
- **详细信息展开/折叠**：窗口高度与内容 220 ms 缓动过渡，与 1.x 相同。
- **询问在窗口内完成**：密码、文件名编码、非法文件名、回收站提示、解压上限沿用 1.x 对话框的内容与布局，直接显示在主窗口内，窗口高度随内容调整。
- **任务栏按钮同步显示进度**（暂停变黄、失败变红），出错时闪烁提醒；Windows 11 下窗口为圆角。

## ⚡ 产品行为（与 1.x 一致）

<table>
<tr><td width="28%"><b>📁 目录结构与防冲突</b></td><td>
以包名建立根目录并完整保留包内层级；仅当包内<b>恰好只有一个与包名同名的子目录</b>时折叠这一级；<code>.tar.gz</code> / <code>.tgz</code> 等按内容确认内层 TAR 后展开；目标已存在时自动递增为 <code>名称 (2)</code>，<b>绝不覆盖</b>。
</td></tr>
<tr><td><b>🗑️ 移入回收站与安全校验</b></td><td>
只回收本次真正读取过的源卷；解压时每个文件都已按 CRC32 校验，交付后再核对目录结构与每个文件的长度；回收前用<b>卷序列号 + 128 位文件 ID + 长度 + 修改时间</b>核对源包没被替换，通过 Shell <code>IFileOperation</code> 移入回收站（随时可还原）并核实回收站落点。网络路径等没有回收站的位置、回收站被禁用或容量不足、部分完成、任一校验不一致时<b>保留源包，绝不直接删除</b>。
</td></tr>
<tr><td><b>🎯 57 种格式</b></td><td>
常用归档、分卷入口、压缩流、发行包与磁盘映像；资源管理器可原生打开的 <code>.iso</code> / <code>.vhd(x)</code> 与 Office 容器不登记。
</td></tr>
<tr><td><b>🍏 编码与 macOS 文件</b></td><td>
尊重 ZIP bit 11、Unicode Path 扩展字段与 PAX <code>path</code> 的编码声明；未声明的名称按系统代码页解码，确实不确定时让用户选择（附示例名）。自动过滤 <code>__MACOSX/</code>、<code>.DS_Store</code>、<code>._*</code>。
</td></tr>
<tr><td><b>🛡️ 路径安全</b></td><td>
拒绝绝对路径、<code>..</code>、设备名与链接条目；所有目录逐级相对已验证的父句柄创建，并以句柄最终路径核对，联接点/符号链接无法把写入引出暂存区。非法字符可批量替换为 <code>-</code> 或跳过（此时显示“部分完成”并保留源包）。
</td></tr>
<tr><td><b>📏 输出预算</b></td><td>
按声明大小设置写出上限，防止声明失真写满磁盘；大小未知的流超限时可输入更大的上限后从头重新解压。
</td></tr>
</table>

## 📦 安装

### Scoop（推荐）

```powershell
scoop bucket add unbox https://github.com/sliots/Unbox   # 默认分支需包含 bucket/
scoop install unbox/unbox
# 或者直接用清单地址安装 Rust 分支：
scoop install https://raw.githubusercontent.com/sliots/Unbox/rust/bucket/unbox.json
```

安装后会自动为当前用户登记“打开方式”。随后在 **设置 → 应用 → 默认应用 → Unbox** 中把需要双击解压的扩展名设为 Unbox。`scoop update` 后关联仍指向 `current` 目录，无需重新登记；`scoop uninstall unbox` 会自动移除关联。

### 便携包

从 [Releases](https://github.com/sliots/Unbox/releases) 下载 `Unbox-v2.0.16-win-x64.zip`（可用同页的 `SHA256SUMS.txt` 校验），解压到常用目录后执行：

```powershell
.\unbox.exe register      # 登记关联并打开“默认应用”设置
.\unbox.exe status        # 查看登记状态
.\unbox.exe unregister    # 移除关联
```

旧版（1.x）的关联会被 `unregister` 一并清理。设置文件沿用 `%LOCALAPPDATA%\UnzipProxy\settings.json`，旧版偏好可直接继承。

### 命令行

```powershell
unbox extract D:\Downloads\project.7z --password secret
# 成功时在标准输出打印目标目录；退出码 0 成功 / 2 部分完成 / 1 失败
```

`--skip-invalid` 跳过非法文件名（默认批量重命名），`--cp 936` 指定文件名代码页，`--recycle` 校验通过后回收源包，`--here` 直接解压到压缩包所在文件夹（同名不覆盖，自动加 ` (2)`），`--to <文件夹>` 解压到指定文件夹，`--salvage` 在压缩包损坏时仍交付能解出的文件（退出码 2）。窗口模式同样接受 `--here` 与 `--to`。

```powershell
unbox test D:\Downloads\project.7z          # 只测试；退出码 0 完好 / 2 损坏或密码错误
unbox compress --format 7z D:\Work\project   # 压缩为 D:\Work\project.7z
unbox compress --format 7z --password secret --encrypt-names --volume 700 D:\Work\project
                                             # 加密（含文件名）并按 700 MB 分卷：project.7z.001 …
unbox compress --update D:\Work\old.zip D:\Work\new.txt   # 添加到已有压缩包（同名替换）
unbox settings                       # 查看各项开关
unbox settings toggle PlaySound      # 切换一项（也可用 on / off）
unbox passwords                      # 查看密码本（按成功次数排序）
unbox passwords remove <密码>         # 删除一条；unbox passwords clear 清空
```

## 🗂️ 支持的格式

| 分类 | 扩展名 |
|:---|:---|
| **常用归档** | `.zip` `.zipx` `.7z` `.rar` `.tar` `.ova` `.lzh` `.lha` `.cab` `.arj` |
| **分卷入口** | `.001`（`.7z.001` `.zip.001` 等）`.part1.rar` `.r00` `.z01` |
| **发行包与系统归档** | `.deb` `.rpm` `.cpio` `.xar` `.xip` |
| **映像与虚拟磁盘** | `.wim` `.swm` `.esd` `.dmg` `.squashfs` `.vmdk` `.vdi` `.qcow` `.qcow2` `.fat` `.ntfs` |

| 压缩流 | 普通流 | TAR 短别名 | TAR 长后缀 |
|:---|:---|:---|:---|
| gzip | `.gz` `.gzip` | `.tgz` `.tpz` | `.tar.gz` `.tar.gzip` |
| bzip2 | `.bz2` `.bzip2` | `.tbz2` `.tbz` | `.tar.bz2` `.tar.bzip2` |
| XZ | `.xz` | `.txz` | `.tar.xz` |
| UNIX Compress | `.z` | `.taz` | `.tar.z` |
| LZMA | `.lzma` `.lzma86` | — | `.tar.lzma` |
| Zstandard | `.zst` `.zstd` | `.tzst` `.tzstd` | `.tar.zst` `.tar.zstd` |
| Brotli | `.br` `.brotli` | `.tbr` | `.tar.br` `.tar.brotli` |
| LZ4 / LZ5 / Lizard | `.lz4` `.lz5` `.liz` | `.tlz4` `.tlz5` `.tliz` | `.tar.lz4` `.tar.lz5` `.tar.liz` |
| Lzip | `.lz` | `.tlz` | `.tar.lz` |

格式清单的唯一来源是 [`assets/archive-formats.json`](assets/archive-formats.json)，路由规则、文件选择框和文件关联都由它生成。

## 🛠️ 从源码构建

需要 Windows 10/11 x64、[Rust](https://rustup.rs)（stable，MSVC 工具链）与 Visual Studio Build Tools（提供 `rc.exe`）。

```powershell
cargo build --release -p unbox            # target\release\unbox.exe
copy assets\7z.dll target\release\        # 7z.dll 需与 unbox.exe 同目录
.\scripts\package.ps1                     # 生成 dist\Unbox-v<版本>-win-x64.zip 与 SHA256SUMS.txt
.\scripts\smoke-test.ps1 -PackageDir dist\Unbox-v2.0.16-win-x64
```

在 macOS / Linux 上交叉编译（需要 LLVM 提供 `clang-cl`、`llvm-rc`，首次会自动下载 MSVC CRT 与 Windows SDK）：

```bash
cargo install cargo-xwin
cargo xwin build --release -p unbox --target x86_64-pc-windows-msvc
```

项目结构：

```
crates/unbox-core   平台无关的规则（格式目录、命名、路径策略、文件名解码、清单对账、IPC 协议），可在任何系统上 cargo test
crates/unbox        Windows 程序：Slint 界面、7-Zip COM 工作进程、句柄级文件系统访问、Shell 回收、文件关联
crates/unbox/ui     app.slint 界面与动效
bucket/unbox.json   Scoop 清单（发布时由 CI 自动更新版本与哈希）
```

图标（应用图标由 `appicon/*.svg` 渲染，格式图标由 `icons/*.png` 生成）与完成提示音（`Finished.mp3` 解码为 WAV）都在构建时由 `build.rs` 生成并嵌入 exe，不再需要 resvg 或 FFmpeg。

## 🚀 CI 与发布

- **CI**（`.github/workflows/ci.yml`）：Linux 上检查格式并运行 `unbox-core` 单元测试；Windows 上 Clippy、打包，并用 `scripts/smoke-test.ps1` 端到端验证 ZIP / 中文名 / 同名折叠 / `.tar.gz` / 损坏包 / 关联登记。
- **发布**（`.github/workflows/release.yml`）：推送与 `Cargo.toml` 版本一致的标签即可：

  ```bash
  git tag v2.0.16 && git push origin v2.0.16
  ```

  工作流会构建、测试、创建 GitHub Release（zip + SHA256SUMS.txt），并把新版本号与哈希写回 `rust` 分支的 `bucket/unbox.json`。

## 🔄 跟进上游（1.x C#/C++ 版本）

Rust 版本位于 `rust` 分支，旧的 C#/C++ 源码（`src/`、`tests/`、关联脚本）已从本分支删除；`main` 继续镜像上游 [Snowail/Unbox](https://github.com/Snowail/Unbox)。合并前先看上游改了哪些逻辑，再移植到 `crates/`：

```bash
git remote add upstream https://github.com/Snowail/Unbox.git   # 只需一次
git fetch upstream
git checkout main && git merge upstream/main && git push        # main 继续镜像上游
git checkout rust
git log -p rust..main -- src tests                                # 需要移植的旧版逻辑改动
git merge main                                                    # 合并共用资源
git -c core.quotepath=off status --short | grep -E '^(DU|UD) ' | cut -c4- | xargs -r git rm -q   # 旧源码的“修改/删除”冲突一律保持删除
git commit
```

`assets/`、`icons/`、`appicon/`、`Finished.mp3` 两个版本共用，上游对格式清单、图标、7z.dll 的更新合并后即生效（更换 7z.dll 时同时更新 `scripts/package.ps1` 中的固定哈希）。

## 📜 License & Credits

- 解压引擎：[7-Zip 26.05 ZS v1.5.7 R1 x64](https://github.com/mcmilk/7-Zip-zstd/releases/tag/v26.05-v1.5.7-R1)，分发许可与对应源码见 [THIRD-PARTY.txt](assets/licenses/7zip-zs/THIRD-PARTY.txt)。
- 界面框架：[Slint](https://slint.dev)，按 Slint Royalty-free License 使用，需保留下方署名徽标。

  [![Made with Slint](https://raw.githubusercontent.com/slint-ui/slint/master/logo/MadeWithSlint-logo-light.svg)](https://slint.dev)
- 图标原始设计：[smalllikeart (Flaticon)](https://www.flaticon.com/authors/smalllikeart)，由本项目按格式定制。
- 原始项目：[Snowail/Unbox](https://github.com/Snowail/Unbox)。

本项目代码采用 [MIT License](LICENSE)。
