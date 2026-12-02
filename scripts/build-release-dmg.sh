#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

fail() {
  printf '%s\n' "$1" >&2
  exit 1
}

[[ "$(uname -s)" == Darwin && "$(uname -m)" == arm64 ]] \
  || fail "请在配备 Apple 芯片的 Mac 上构建发布包。"
git diff --quiet HEAD -- || fail "请先提交发布所需的改动，再构建对应提交的安装包。"

if [[ -z "${APPLE_SIGNING_IDENTITY:-}" ]]; then
  APPLE_SIGNING_IDENTITY="$(security find-identity -v -p codesigning \
    | sed -nE 's/^[^"]*"((Developer ID Application|Apple Development): [^"]*)".*$/\1/p' \
    | sed -n '1p')"
fi
[[ -n "$APPLE_SIGNING_IDENTITY" ]] || fail "钥匙串中没有可用的 Apple 签名证书。"
export APPLE_SIGNING_IDENTITY

version="$(node -p 'require("./package.json").version')"
bundle_id="$(node -p 'require("./src-tauri/tauri.conf.json").identifier')"
target=aarch64-apple-darwin
manifest=src-tauri/Cargo.toml
target_dir="$(cargo metadata --manifest-path "$manifest" --format-version 1 --no-deps \
  | node -pe 'JSON.parse(require("fs").readFileSync(0, "utf8")).target_directory')"
bundle_dir="$target_dir/$target/release/bundle"
app="$bundle_dir/macos/dsh-launcher.app"
dmg_name="dsh-launcher_${version}_aarch64.dmg"
dmg="$bundle_dir/dmg/$dmg_name"

mkdir -p tmp
export TMPDIR="$PWD/tmp"
pnpm verify
pnpm tauri build --target "$target" --bundles app,dmg

signed_requirement() {
  local bundle="$1" details authority requirement
  details="$(codesign -dv --verbose=4 "$bundle" 2>&1)" || fail "无法读取应用签名。"
  authority="$(sed -n 's/^Authority=//p' <<< "$details" | sed -n '1p')"
  [[ "$authority" == "$APPLE_SIGNING_IDENTITY" ]] || fail "应用所用的证书与指定身份不符。"

  details="$(codesign -d -r- "$bundle" 2>&1)" || fail "无法读取应用签名身份。"
  requirement="$(sed -n -E 's/^(#[[:space:]]*)?designated => //p' <<< "$details")"
  [[ "$requirement" == *"anchor apple"* && "$requirement" == *"certificate "* && "$requirement" != *cdhash* ]] \
    || fail "应用签名缺少可跨版本保留授权的 Apple 证书身份。"
  codesign --verify --deep --strict --all-architectures "$bundle" >&2 \
    || fail "应用的代码签名无效。"
  codesign --verify --all-architectures \
    "-R=($requirement) and identifier \"$bundle_id\" and anchor apple generic" "$bundle" >&2 \
    || fail "应用签名未通过 Apple 证书和应用标识校验。"
  printf '%s\n' "$requirement"
}

[[ -f "$dmg" ]] || fail "找不到与版本和架构匹配的安装包。"
build_requirement="$(signed_requirement "$app")"
mount_point="$(mktemp -d "$PWD/tmp/release-mount.XXXXXX")"
cleanup() {
  hdiutil detach "$mount_point" >/dev/null 2>&1 || true
  rmdir "$mount_point" 2>/dev/null || true
}
trap cleanup EXIT
hdiutil attach -readonly -nobrowse -noautoopen -mountpoint "$mount_point" "$dmg"

installer_app="$mount_point/dsh-launcher.app"
plist="$installer_app/Contents/Info.plist"
executable="$installer_app/Contents/MacOS/dsh-launcher"
[[ -d "$installer_app" && ! -L "$installer_app" ]] || fail "安装包缺少 dsh-launcher.app。"
[[ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$plist")" == "$bundle_id" ]] \
  || fail "安装包内的应用标识不符。"
[[ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleExecutable' "$plist")" == dsh-launcher && -x "$executable" ]] \
  || fail "安装包内的应用入口不符。"
[[ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$plist")" == "$version" ]] \
  || fail "安装包内的应用版本与发布版本不符。"
[[ "$(lipo -archs "$executable")" == arm64 ]] || fail "安装包内的可执行文件必须是 arm64。"
[[ "$(signed_requirement "$installer_app")" == "$build_requirement" ]] \
  || fail "安装包和构建出的应用签名身份不一致。"
hdiutil detach "$mount_point"
rmdir "$mount_point"
trap - EXIT

DSH_TEST_UPDATE_APP="$app" DSH_TEST_UPDATE_DMG="$dmg" \
  cargo test --manifest-path "$manifest" --locked --lib \
  update::macos::tests::signed_dmg_replaces_an_isolated_launcher -- --ignored --exact

out="$PWD/tmp/releases/v$version"
mkdir -p "$out"
cp "$dmg" "$out/$dmg_name"
(cd "$out" && shasum -a 256 "$dmg_name" > SHA256SUMS.txt)
printf '发布包：%s\n' "$out/$dmg_name" "$out/SHA256SUMS.txt"
