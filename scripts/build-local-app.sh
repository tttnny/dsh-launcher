#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

BUNDLE="src-tauri/target/release/bundle/macos/dsh-launcher.app"
DEST="/Applications/dsh-launcher.app"
SIGN_ID="$(security find-identity -v -p codesigning | sed -n 's/.*"\(Apple Development: [^"]*\)".*/\1/p' | head -1)"
[ -n "$SIGN_ID" ] || { echo "错误：钥匙串里找不到 Apple Development 证书。" >&2; exit 1; }
echo "签名身份: $SIGN_ID"

if [ "${1:-}" != "--no-build" ]; then
  APPLE_SIGNING_IDENTITY="$SIGN_ID" pnpm tauri build --bundles app
elif [ ! -d "$BUNDLE" ]; then
  echo "错误：$BUNDLE 不存在，去掉 --no-build 先构建一次。" >&2; exit 1
fi

signed_by() { codesign -dv --verbose=4 "$1" 2>&1 | sed -n 's/^Authority=//p' | head -1; }
ACTUAL="$(signed_by "$BUNDLE")"
if [ "$ACTUAL" != "$SIGN_ID" ]; then
  echo "产物当前签名身份为 '${ACTUAL:-<无>}'，补签为 $SIGN_ID"
  codesign --force --deep --sign "$SIGN_ID" "$BUNDLE"
  ACTUAL="$(signed_by "$BUNDLE")"
  [ "$ACTUAL" = "$SIGN_ID" ] || { echo "错误：补签后签名身份是 '${ACTUAL:-<无>}'，期望 '$SIGN_ID'。" >&2; exit 1; }
fi

DR="$(codesign -d -r- "$BUNDLE" 2>&1 | sed -n 's/^#* *designated => //p')"
[[ "$DR" != *cdhash* ]] || { echo "错误：DR 仍含 cdhash，TCC 授权会随重建失效：$DR" >&2; exit 1; }

pkill -f "dsh-launcher.app" 2>/dev/null || true
sleep 1
rm -rf "$DEST" && ditto "$BUNDLE" "$DEST"
codesign --verify --deep --strict "$DEST"
printf '\n已安装: %s\nDesignated requirement:\n  %s\n' "$DEST" "$DR"
