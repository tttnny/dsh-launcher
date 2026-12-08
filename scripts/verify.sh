#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

MANIFEST="src-tauri/Cargo.toml"
usage() {
  echo "用法: scripts/verify.sh [--quick]"
  echo "  （无参数）全部检查；--quick 只跑 clippy 与 Rust 测试。"
}

MODE="full"
case "${1:-}" in
  "") ;;
  --quick) MODE="quick" ;;
  -h | --help) usage; exit 0 ;;
  *) echo "错误：未知参数 '$1'。" >&2; usage >&2; exit 2 ;;
esac

require() {
  command -v "$1" >/dev/null 2>&1 || { echo "错误：找不到 ${1}（${2}）。" >&2; exit 1; }
}
require cargo "装 Rust 工具链：https://rustup.rs；还需要 rustfmt 与 clippy 组件"
if [ "$MODE" = full ]; then
  require node "装 Node.js"
  require pnpm "corepack enable 之后即可使用仓库里的 pnpm"
fi

SUITES=(scripts/*.test.mjs)
[ -e "${SUITES[0]}" ] || SUITES=()

mkdir -p tmp
VERIFY_TMPDIR=$(mktemp -d "$PWD/tmp/v.XXXXXX")
trap 'rm -rf -- "$VERIFY_TMPDIR"' EXIT

TOTAL=$([ "$MODE" = quick ] && echo 2 || echo $((7 + ${#SUITES[@]})))
STEPS=0
step() {
  STEPS=$((STEPS + 1))
  printf '\n──── [%d/%d] %s\n     $ %s\n' "$STEPS" "$TOTAL" "$1" "${*:2}"
  local s=0
  "${@:2}" || s=$?
  [ "$s" -eq 0 ] || { printf '\n错误：第 %d 步「%s」失败（退出码 %d）。\n' "$STEPS" "$1" "$s" >&2; exit 1; }
}

echo "verify: 模式 ${MODE}，共 ${TOTAL} 步"
if [ "$MODE" = quick ]; then
  step "Clippy（warning 即错）" cargo clippy --manifest-path "$MANIFEST" --workspace --all-targets --locked -- -D warnings
  step "Rust 测试" env TMPDIR="$VERIFY_TMPDIR" cargo test --manifest-path "$MANIFEST" --workspace --locked
else
  step "Rust 格式检查（cargo fmt --check）" cargo fmt --manifest-path "$MANIFEST" --all -- --check
  step "Clippy（warning 即错）" cargo clippy --manifest-path "$MANIFEST" --workspace --all-targets --locked -- -D warnings
  step "Rust 测试" env TMPDIR="$VERIFY_TMPDIR" cargo test --manifest-path "$MANIFEST" --workspace --locked
  step "版本同步（package.json / Cargo.toml / tauri.conf.json）" node scripts/check-versions.mjs
  step "注释基线（禁止新增注释）" node scripts/check-comments.mjs
  for suite in ${SUITES[@]+"${SUITES[@]}"}; do
    step "源码级测试 ${suite}" env TMPDIR="$VERIFY_TMPDIR" node --test "$suite"
  done
  step "前端格式检查（prettier --check）" pnpm exec prettier --check .
  step "前端构建（vue-tsc --noEmit && vite build）" pnpm build
fi
printf '\n全部通过：%d 步，用时 %d 秒。\n' "$STEPS" "$SECONDS"
