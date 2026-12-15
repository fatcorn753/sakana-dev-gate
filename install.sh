#!/bin/sh
# dev-gate を sakana のユーザー middleware ディレクトリへ導入する。
#   install.sh           GitHub Release から取得し、SHA256SUMS で検証して導入
#   install.sh --local   このリポジトリの dev_gate.wasm と manifest.toml を導入
set -eu

REPO="fatcorn753/sakana-dev-gate"
TAG="${DEV_GATE_TAG:-latest}"

case "$(uname -s)" in
  Darwin) BASE="$HOME/Library/Application Support" ;;
  *)      BASE="${XDG_CONFIG_HOME:-$HOME/.config}" ;;
esac
DEST="$BASE/ai.sakana.sakanacode/wasm_middleware/dev-gate"

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1
  else shasum -a 256 "$1" | cut -d' ' -f1; fi
}

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

if [ "${1:-}" = "--local" ]; then
  HERE="$(cd "$(dirname "$0")" && pwd)"
  [ -f "$HERE/dev_gate.wasm" ] || { echo "dev_gate.wasm がありません。先に ./build.sh を実行してください。" >&2; exit 1; }
  cp "$HERE/dev_gate.wasm" "$HERE/manifest.toml" "$TMP/"
else
  if [ "$TAG" = "latest" ]; then URL="https://github.com/$REPO/releases/latest/download"
  else URL="https://github.com/$REPO/releases/download/$TAG"; fi
  for f in dev_gate.wasm manifest.toml SHA256SUMS; do
    curl -fsSL "$URL/$f" -o "$TMP/$f"
  done
  (
    cd "$TMP"
    for f in dev_gate.wasm manifest.toml; do
      want="$(grep " $f\$" SHA256SUMS | cut -d' ' -f1)"
      got="$(sha256_of "$f")"
      [ -n "$want" ] && [ "$want" = "$got" ] || { echo "チェックサム不一致: $f" >&2; exit 1; }
    done
  )
fi

mkdir -p "$DEST"
cp "$TMP/dev_gate.wasm" "$TMP/manifest.toml" "$DEST/"
echo "導入しました: $DEST"
echo "確認: sakana module list"
