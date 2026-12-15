#!/bin/sh
# Sakana Code のソースを一時 clone し、その中で dev_gate.wasm をビルドして持ち帰る。
# `sakana module build` は Sakana Code のソース checkout の中でしか動かないため。
set -eu

HERE="$(cd "$(dirname "$0")" && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

git clone --depth 1 https://github.com/SakanaAI/SakanaCode.git "$TMP/SakanaCode"
WORK="$TMP/SakanaCode/dev-gate"
mkdir -p "$WORK/.cargo"
cp -R "$HERE/src" "$HERE/Cargo.toml" "$HERE/manifest.toml" "$WORK/"

# 成果物にホームディレクトリのパス(ユーザー名)が埋め込まれないよう、パスを置換する。
# `sakana module build` は RUSTFLAGS を引き継がないので、.cargo/config.toml で渡す。
CARGO_HOME_DIR="${CARGO_HOME:-$HOME/.cargo}"
RUSTUP_HOME_DIR="${RUSTUP_HOME:-$HOME/.rustup}"
cat > "$WORK/.cargo/config.toml" <<TOML
[build]
rustflags = [
  "--remap-path-prefix=$CARGO_HOME_DIR=/cargo",
  "--remap-path-prefix=$RUSTUP_HOME_DIR=/rustup",
  "--remap-path-prefix=$TMP=/build",
  "--remap-path-prefix=$HOME=/home",
]
TOML

(cd "$WORK" && sakana module build manifest.toml)

# 置換が効かず、パスが残ったら失敗させる。
if strings -a "$WORK/dev_gate.wasm" | grep -qF "$HOME"; then
  echo "エラー: dev_gate.wasm にホームディレクトリのパスが残っています。" >&2
  exit 1
fi

cp "$WORK/dev_gate.wasm" "$HERE/dev_gate.wasm"
echo "作成しました: $HERE/dev_gate.wasm"
