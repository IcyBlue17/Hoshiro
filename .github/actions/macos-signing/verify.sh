#!/usr/bin/env bash
# 检查 .app 的签名是否符合本次构建选用的签名方式。
# 用法：verify.sh <Hoshiro.app> <developer-id|self-signed|adhoc> <notarized: true|false>
set -euo pipefail
app="$1" mode="$2" notarized="${3:-false}"

codesign --verify --deep --strict --verbose=2 "$app"
info="$(codesign -d --verbose=4 "$app" 2>&1)"
req="$(codesign -d -r- "$app" 2>&1 | grep designated || true)"
echo "$req"

case "$mode" in
  developer-id)
    grep -q "Authority=Developer ID Application" <<<"$info" || { echo "::error::不是 Developer ID 签名"; echo "$info"; exit 1; }
    # Hardened Runtime（公证的前提）
    grep -Eq "flags=0x[0-9a-f]*\(.*runtime.*\)" <<<"$info" || { echo "::error::没有开启 Hardened Runtime"; echo "$info"; exit 1; }
    grep -q "Timestamp=" <<<"$info" || { echo "::error::签名没有安全时间戳"; exit 1; }
    ents="$(codesign -d --entitlements - --xml "$app" 2>/dev/null || true)"
    grep -q "com.apple.security.device.audio-input" <<<"$ents" || { echo "::error::entitlements 缺少麦克风权限"; exit 1; }
    if [ "$notarized" = "true" ]; then
      xcrun stapler validate "$app"
      spctl --assess --type execute --verbose=4 "$app" 2>&1 | tee /dev/stderr | grep -q "Notarized Developer ID" \
        || { echo "::error::Gatekeeper 没有认可公证"; exit 1; }
    fi
    ;;
  self-signed)
    # 自签名证书的身份要求写作 "certificate root"，ad-hoc 签名则是 "cdhash"
    if ! grep -q 'certificate' <<<"$req" || grep -q 'cdhash' <<<"$req"; then
      echo "::error::app 不是用证书签名的（可能退回了 ad-hoc）"; exit 1
    fi
    ;;
  adhoc)
    echo "::notice::ad-hoc 签名，只检查签名完整性"
    ;;
  *) echo "::error::未知签名方式 $mode"; exit 1 ;;
esac
echo "签名检查通过（${mode}，公证：${notarized}）"
