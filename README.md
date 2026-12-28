# dsh-launcher

DeepSeek Harness（DSH）的桌面启动器。它把多份 DSH 版本、多个运行实例和各自的配置放进一个窗口里管理，省去手动切换目录、拼环境变量。

## 能做什么

- **主机**：管理本机，也可以用 ssh 管理远程机器；每台主机拥有自己的版本、DSH_HOME、Profile 和实例。
- **版本**：列出、安装和删除 DSH 版本，并指定哪个版本作为终端里的 `dsh` 命令。
- **DSH_HOME**：创建独立的 DSH_HOME 目录，让不同实例的数据互不干扰。
- **Profile**：新建、复制、改名和删除 Profile，给实例套用不同的设置。
- **实例**：新建、复制、启动、停止、重启和删除实例；查看运行状态与依赖自检结果，打开实例窗口和终端。
- **插件**：在实例详情页的「插件」标签里查看和调整该实例使用的插件。
- **设置**：调整启动器的全局选项。

从 npm 安装 DSH 时，启动器会在目标机器上检查电脑操作动画。若该版本依赖树中存在版本匹配的 `dsh-cua-animations`，但缺少对应平台的动画程序，且包内提供构建脚本，启动器会尝试编译一次。macOS 需要 Swift，Windows 需要 .NET SDK；仅在 macOS / Windows（arm64 或 x64）上补建。工具链缺失时跳过；编译失败时记录提示并继续安装。启动已有实例时不会触发补建。

## 界面

- **实例**：所有机器上的实例按机器分组显示，支持按机器筛选与搜索；启动、打开、停止、重启和进入详情都在这一页完成。
- **安装**：按机器查看已安装与可安装的 DSH 版本，安装、删除版本，或把某个版本设为终端里的 `dsh` 命令。
- **数据**：管理每台机器的 DSH_HOME（数据目录）与其中的 Profile。
- **机器**：添加、编辑、测试和删除本机与远程主机，查看每台机器的运行环境。
- **设置**：主题、窗口与启动、完全磁盘访问权限、日志、代理、更新和数据目录等启动器选项。

## 技术栈

- 前端：Vue 3、TypeScript、Vite、Pinia、Vue Router、Arco Design Vue
- 桌面端：Tauri 2（Rust）
- 包管理：pnpm

## 环境要求

- 配备 Apple 芯片的 Mac，运行 macOS 12.0 或更高版本
- Node.js 与 pnpm（用 `corepack enable` 启用 pnpm）
- Rust 工具链（通过 [rustup](https://rustup.rs) 安装，需要 rustfmt 和 clippy 组件）

## 开发

```bash
pnpm install       # 安装依赖
pnpm tauri-dev     # 启动开发模式，前端热更新并打开桌面窗口
pnpm dev           # 只启动前端页面（http://localhost:1420）
```

## 构建

```bash
pnpm build         # 类型检查并打包前端
pnpm tauri build   # 打出桌面安装包（dmg）
pnpm app:local     # 本机构建并用开发证书签名，安装到 /Applications 供自测
```

从 `v0.0.1-rc.5` 起，桌面启动器只发布 Apple 芯片版 DMG。在 Apple 芯片 Mac 上切到要发布的提交，运行 `pnpm release:build`。脚本使用本机钥匙串里的签名证书，也可以用 `APPLE_SIGNING_IDENTITY` 指定证书的完整名称。脚本运行完整检查，核对 DMG 中的应用标识、入口、版本、架构和签名，并在隔离目录实测原位替换。通过后，DMG 和 `SHA256SUMS.txt` 放在 `tmp/releases/v<版本号>/`。

把对应的 Git 标签推到 GitHub，再从本机上传：

```bash
version=$(node -p 'require("./package.json").version')
tag="v$version"
dir="tmp/releases/$tag"
gh release create "$tag" \
  "$dir/dsh-launcher_${version}_aarch64.dmg#Signed macOS installer" \
  "$dir/SHA256SUMS.txt" --verify-tag --latest --title "$tag" --generate-notes
```

连续发布需要保持同一应用签名身份。用户在启动器内点击「重启」后即可安装签名身份一致的新版，并沿用 macOS 已授予的权限。旧版未签名、没有重启更新功能，或更换了签名身份时，需要先用 DMG 手动安装一次。本机可用与已安装版本签名身份一致的 Apple Development 证书验证更新。公开分发建议使用 Developer ID Application 证书并公证，公证可同时配置 `APPLE_ID`、`APPLE_PASSWORD`（应用专用密码）和 `APPLE_TEAM_ID` 启用。

## 合并前检查

```bash
pnpm verify          # 运行完整检查
pnpm verify:quick    # 只跑 clippy 与 Rust 测试
pnpm format          # 用 prettier 格式化代码
```

推送到 `main` 或更新目标为 `main` 的拉取请求时，GitHub Actions 会在 macOS 上运行同一套 `pnpm verify`。同一分支或拉取请求有更新时，CI 会取消正在检查旧提交的运行。

注释基线（`scripts/comment-baseline.json`）按文件记录允许保留的注释行数，只降不升；当前基线已清零，等同于硬禁止注释：`src/`、`src-tauri/` 源码、`scripts/` 以及 `prettier.config.mjs`、`vite.config.ts` 中的任何新增注释都会让 `pnpm verify` 失败（提交时 `pre-commit` 钩子还会对暂存改动跑同一基线、rustfmt 和 Prettier 检查）。要放宽只能在 PR 里显式运行 `node scripts/check-comments.mjs --update --allow-increase` 并说明理由。

## 目录结构

```
src/          Vue 前端（页面、组件、状态、接口）
src-tauri/    Tauri 桌面端（Rust 后端与打包配置）
shared/       前后端共享配置
scripts/      构建、校验等辅助脚本
```
