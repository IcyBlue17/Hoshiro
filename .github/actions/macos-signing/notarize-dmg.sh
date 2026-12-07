#!/usr/bin/env bash
# 签名、公证并 staple 一个 .dmg（tauri 只公证其中的 .app）。需要 macos-signing 动作导出的
# APPLE_SIGNING_IDENTITY、APPLE_API_KEY（Key ID）、APPLE_API_ISSUER、APPLE_API_KEY_PATH。
# 用法：notarize-dmg.sh <file.dmg>...
set -euo pipefail
for dmg in "$@"; do
  echo "== $dmg"
  codesign --force --timestamp --sign "$APPLE_SIGNING_IDENTITY" "$dmg"
  out="$(xcrun notarytool submit "$dmg" --key "$APPLE_API_KEY_PATH" --key-id "$APPLE_API_KEY" \
    --issuer "$APPLE_API_ISSUER" --wait --timeout 30m --output-format json)"
  echo "$out"
  status="$(plutil -extract status raw -o - - <<<"$out" 2>/dev/null || true)"
  if [ "$status" != "Accepted" ]; then
    id="$(plutil -extract id raw -o - - <<<"$out" 2>/dev/null || true)"
    if [ -n "$id" ]; then
      xcrun notarytool log "$id" --key "$APPLE_API_KEY_PATH" --key-id "$APPLE_API_KEY" --issuer "$APPLE_API_ISSUER" || true
    fi
    echo "::error::$dmg 公证失败（状态：${status:-未知}）"
    exit 1
  fi
  xcrun stapler staple "$dmg"
  xcrun stapler validate "$dmg"
  spctl --assess --type open --context context:primary-signature --verbose=4 "$dmg"
done
