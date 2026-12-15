# sakana-dev-gate

[Sakana Code](https://github.com/SakanaAI/SakanaCode)(`sakana` CLI)用の Wasm middleware プラグインです。
**ファイルを編集したのに build / lint / test を確認しないまま「完了」と報告することを防ぎます。**

An unofficial middleware plugin for Sakana Code. After the agent edits files, it nudges the agent to run build / lint / test before it reports the work as done.

## 動き

1. `tool.after_execute`: `write_file` / `edit_file` / `apply_patch` でコードを編集したら「未検証」と記録します。`.md`・`.txt`・画像・ロックファイルだけの編集は無視します。`cargo test`・`npm test`・`pytest`・`go test`・`make test`・`tsc`・`eslint`・`ruff` などの成功で「検証済み」に戻します。出力に失敗らしい文字列(`error:`、`failed` など)があれば成功扱いにしません。
2. `turn.end`: 未検証のまま終わろうとしたら、`session.continue` で検証を促します。プロジェクト直下の `Cargo.toml`・`package.json`・`pyproject.toml`・`go.mod`・`Makefile` から、実行するコマンドの例も添えます。**これらが 1 つも無いプロジェクトでは、何も促しません**(実行するものが無いため)。
3. 促すのは同じ未検証状態に対して **1 回だけ**です。それでも検証しなければ通します。サブエージェントには働きません。

### トークン消費について

催促 1 回につき、エージェントが 1 ターン余分に動きます(検証コマンドの実行と結果の確認)。空振りを減らすため、ドキュメント編集と検証手段の無いプロジェクトでは動かず、催促も 1 回に絞っています。

プラグインはプロセスを起動できない読み取り専用の Wasm サンドボックスで動くので、テストを自分で走らせることはしません。**監視して催促するだけ**です。ネットワークも書き込みも使いません。

## インストール(ビルド済み)

[Releases](https://github.com/fatcorn753/sakana-dev-gate/releases) の `dev_gate.wasm` を入れます。

```bash
curl -fsSL https://raw.githubusercontent.com/fatcorn753/sakana-dev-gate/main/install.sh | sh
```

`install.sh` は、Release から `manifest.toml` と `dev_gate.wasm` を取得し、`SHA256SUMS` で検証してから次に置きます。先に中身を読みたい場合は、上の URL を開いて確認してください。

- macOS: `~/Library/Application Support/ai.sakana.sakanacode/wasm_middleware/dev-gate/`
- Linux: `${XDG_CONFIG_HOME:-~/.config}/ai.sakana.sakanacode/wasm_middleware/dev-gate/`

確認:

```bash
sakana module list   # @me/dev-gate が enabled なら導入済み
```

プロジェクトごとに無効にするには、そのプロジェクトの `.sakana/config.toml` に書きます。

```toml
[runtime.middleware_activation.modules]
"@me/dev-gate" = false
```

アンインストールは、上のディレクトリを削除するだけです。

## ソースからビルド

`sakana module build` は Sakana Code のソース checkout の中でしか動かないので、`build.sh` が一時的に clone して、その中でビルドします。必要なもの: `git`、Rust(`rustup`)、`cargo-component`、`wasm32-wasip1` ターゲット。

```bash
rustup target add wasm32-wasip1
cargo install cargo-component --locked
./build.sh        # dev_gate.wasm を作る
./install.sh --local   # 手元のビルドを導入する
```

単体テスト(ホスト上で動く):

```bash
cargo test
```

## 制限

- 検証コマンドの判定は、コマンド文字列の部分一致です。独自のスクリプトで検証する場合は認識されず、1 回促したあとに通します。
- 失敗の判定は、ツールの成功フラグと出力中の文字列に頼ります。
- `bash` での書き換えは、次の形だけ編集として数えます(v0.2.0〜): `>` / `>>` / `&>` のリダイレクト、`tee`、`sed -i`、`perl -i`、`cp` / `mv` の宛先。ドキュメントの拡張子、`/dev` と `/tmp` への書き込み、heredoc の本文、クォート内の `>` は数えません。`python script.py` が書くファイルなど、コマンドから書き込み先を読み取れないものは数えません。
- 動作確認は、sakana 0.2.1 の `bash` ツールと Python プロジェクトで行いました。ほかのツール名や言語では未検証です。

## ライセンス

Apache License 2.0。Sakana Code の公式プロジェクトではありません。
