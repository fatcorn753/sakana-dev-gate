//! dev-gate: 「検証せずに完了を名乗る」ことを防ぐ middleware。
//!
//! middleware は読み取り専用の WASI サンドボックスで動き、プロセスを起動できない。
//! そのためテストを自分で走らせず、エージェントの行動を監視する:
//!
//! - `tool.after_execute`: ファイルを書き換えたら「未検証」、build/lint/test 系の
//!   コマンドが成功したら「検証済み」を state に記録する。
//! - `turn.end`: 未検証のまま終わろうとしたら `session.continue` で検証を促す。
//!   促すのは `MAX_NUDGES` 回まで。それでも検証しないときは通して、無限ループを避ける。

#[cfg(target_arch = "wasm32")]
#[rustfmt::skip]
#[allow(warnings)]
mod bindings;
#[cfg(target_arch = "wasm32")]
mod sakanacode_abi;

pub use sakanacode_sdk::middleware as protocol;

use protocol::{MiddlewareAction, MiddlewareEventEnvelope};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;

/// 同じ未検証状態に対して促す最大回数。
const MAX_NUDGES: u32 = 1;

/// ファイルを書き換えるツール名。
const WRITE_TOOLS: &[&str] = &["write_file", "edit_file", "apply_patch"];

/// 編集しても検証を促さない拡張子(ドキュメント・ロック・画像など)。
const NON_CODE_EXTS: &[&str] = &[
    "md", "mdx", "txt", "rst", "adoc", "lock", "log", "csv", "svg", "png", "jpg", "jpeg", "gif",
    "webp", "ico", "pdf", "license",
];

/// 検証コマンドとみなす部分文字列(小文字で比較)。
const VERIFY_PATTERNS: &[&str] = &[
    "cargo test",
    "cargo build",
    "cargo check",
    "cargo clippy",
    "npm test",
    "npm run test",
    "npm run build",
    "npm run lint",
    "pnpm test",
    "pnpm run test",
    "pnpm build",
    "pnpm lint",
    "yarn test",
    "yarn build",
    "yarn lint",
    "pytest",
    "python -m unittest",
    "go test",
    "go build",
    "go vet",
    "make test",
    "make build",
    "make check",
    "make lint",
    "tsc",
    "eslint",
    "ruff",
    "vitest",
    "jest",
    "gradlew test",
    "gradlew build",
];

/// 出力にこれが含まれるときは、ツール自体が成功扱いでも検証失敗とみなす。
const FAILURE_MARKERS: &[&str] = &[
    "test result: failed",
    " failed",
    "error[e",
    "error:",
    "traceback (most recent call last)",
    "npm err!",
    "build failed",
];

#[derive(Serialize, Deserialize, Default, Debug, PartialEq, Clone)]
pub struct State {
    /// 最後の検証以降にファイルを書き換えたか。
    #[serde(default)]
    pub dirty: bool,
    /// 現在の未検証状態に対して促した回数。
    #[serde(default)]
    pub nudges: u32,
}

/// 検証コマンドの出力が成功を示すか。
fn verify_passed(success: bool, result: &str) -> bool {
    if !success {
        return false;
    }
    let lower = result.to_lowercase();
    !FAILURE_MARKERS.iter().any(|m| lower.contains(m))
}

/// `tool_input`(JSON 文字列)からシェルコマンド文字列を取り出す。
fn command_of(tool_input: &str) -> Option<String> {
    let v: Value = serde_json::from_str(tool_input).ok()?;
    for key in ["command", "cmd"] {
        match v.get(key) {
            Some(Value::String(s)) => return Some(s.clone()),
            Some(Value::Array(a)) => {
                let parts: Vec<&str> = a.iter().filter_map(Value::as_str).collect();
                if !parts.is_empty() {
                    return Some(parts.join(" "));
                }
            }
            _ => {}
        }
    }
    None
}

/// 書き換えツールの入力から、対象ファイルのパスを取り出す。
fn touched_paths(tool_name: &str, tool_input: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<Value>(tool_input) else {
        return Vec::new();
    };
    if tool_name == "apply_patch" {
        let patch = v.get("input").and_then(Value::as_str).unwrap_or("");
        return patch
            .lines()
            .filter_map(|l| {
                ["*** Add File: ", "*** Update File: ", "*** Delete File: ", "*** Move to: "]
                    .iter()
                    .find_map(|p| l.strip_prefix(p))
            })
            .map(|p| p.trim().to_string())
            .collect();
    }
    ["path", "file_path", "filename"]
        .iter()
        .filter_map(|k| v.get(*k).and_then(Value::as_str))
        .map(str::to_string)
        .collect()
}

/// パスがドキュメント等で、検証の対象にならないか。
fn is_non_code(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or(&name);
    NON_CODE_EXTS.contains(&ext)
}

fn is_verify_command(command: &str) -> bool {
    let lower = command.to_lowercase();
    VERIFY_PATTERNS.iter().any(|p| lower.contains(p))
}

/// プロジェクト直下のファイルから、検証コマンドの候補を推定する。
pub fn suggest_commands(cwd: &str) -> Vec<&'static str> {
    let root = Path::new(cwd);
    let mut out = Vec::new();
    if root.join("Cargo.toml").exists() {
        out.push("cargo test");
    }
    if root.join("package.json").exists() {
        out.push("npm test");
    }
    if root.join("pyproject.toml").exists() || root.join("pytest.ini").exists() {
        out.push("pytest");
    }
    if root.join("go.mod").exists() {
        out.push("go test ./...");
    }
    if root.join("Makefile").exists() {
        out.push("make test");
    }
    out
}

/// ツール実行後の state 更新。
pub fn on_tool_after(mut state: State, tool_name: &str, tool_input: &str, result: &str, success: bool) -> State {
    if success && WRITE_TOOLS.contains(&tool_name) {
        let paths = touched_paths(tool_name, tool_input);
        // パスが読めないときは安全側(未検証)に倒す。全部ドキュメントなら無視する。
        if paths.is_empty() || paths.iter().any(|p| !is_non_code(p)) {
            state.dirty = true;
            state.nudges = 0;
        }
        return state;
    }
    if let Some(cmd) = command_of(tool_input) {
        if is_verify_command(&cmd) && verify_passed(success, result) {
            state.dirty = false;
            state.nudges = 0;
        }
    }
    state
}

/// ターン終了時の判断。促すメッセージがあれば返す。
pub fn on_turn_end(mut state: State, cwd: &str, is_subagent: bool) -> (State, Option<String>) {
    if !state.dirty || is_subagent {
        return (state, None);
    }
    if state.nudges >= MAX_NUDGES {
        // 促しても検証しなかった。以後は黙って通し、次の書き換えまで再開しない。
        state.dirty = false;
        state.nudges = 0;
        return (state, None);
    }
    let cmds = suggest_commands(cwd);
    if cmds.is_empty() {
        // 検証コマンドの当てがないプロジェクトでは、促しても無駄なので黙って通す。
        state.dirty = false;
        state.nudges = 0;
        return (state, None);
    }
    state.nudges += 1;
    let msg = format!(
        "[dev-gate] 変更後の検証が未確認です。完了報告の前に {} などを実行して結果を確認してください。\
         実行できないなら、未検証と明記して報告してください。",
        cmds.join(" / ")
    );
    (state, Some(msg))
}

fn state_of(event: &Value) -> State {
    event
        .get("state")
        .and_then(|s| serde_json::from_value(s.clone()).ok())
        .unwrap_or_default()
}

/// 1 イベントを処理して (新しい state, actions) を返す。純粋関数。
pub fn process(event: &Value) -> (State, Vec<Value>) {
    let state = state_of(event);
    let point = event.get("point").and_then(Value::as_str).unwrap_or("");
    let payload = event.get("payload").cloned().unwrap_or(Value::Null);
    let runtime = event.get("runtime").cloned().unwrap_or(Value::Null);
    match point {
        "tool.after_execute" => {
            let s = |k: &str| payload.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            let ok = payload.get("success").and_then(Value::as_bool).unwrap_or(false);
            (on_tool_after(state, &s("tool_name"), &s("tool_input"), &s("tool_result"), ok), vec![])
        }
        "turn.end" => {
            let cwd = runtime.get("cwd").and_then(Value::as_str).unwrap_or("");
            let sub = runtime.get("is_subagent").and_then(Value::as_bool).unwrap_or(false);
            let (state, msg) = on_turn_end(state, cwd, sub);
            let actions = msg
                .map(|m| vec![json!({"type": "session.continue", "content": m})])
                .unwrap_or_default();
            (state, actions)
        }
        _ => (state, vec![]),
    }
}

/// Handle one validated middleware event.
pub fn handle(event: &MiddlewareEventEnvelope) -> Vec<MiddlewareAction> {
    let value = match serde_json::to_value(event) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let before = state_of(&value);
    let (after, actions) = process(&value);
    #[cfg(target_arch = "wasm32")]
    if after != before {
        if let Ok(json) = serde_json::to_string(&after) {
            bindings::sakanacode::middleware::host::set_state(&json);
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (&before, &after);
    actions
        .into_iter()
        .filter_map(|a| serde_json::from_value(a).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(state: Value, name: &str, input: &str, result: &str, ok: bool) -> Value {
        json!({"point":"tool.after_execute","state":state,
               "payload":{"tool_name":name,"tool_input":input,"tool_result":result,"success":ok},
               "runtime":{"cwd":"/nonexistent"}})
    }
    fn end(state: Value, sub: bool) -> Value {
        json!({"point":"turn.end","state":state,"payload":{},
               "runtime":{"cwd":env!("CARGO_MANIFEST_DIR"),"is_subagent":sub}})
    }

    #[test]
    fn edit_marks_dirty_and_turn_end_nudges() {
        let (s, _) = process(&tool(json!({}), "edit_file", "{}", "ok", true));
        assert!(s.dirty);
        let (s, a) = process(&end(serde_json::to_value(&s).unwrap(), false));
        assert_eq!(s.nudges, 1);
        assert_eq!(a.len(), 1);
        assert_eq!(a[0]["type"], "session.continue");
    }

    #[test]
    fn passing_verify_clears_dirty() {
        let st = json!({"dirty":true,"nudges":1});
        let (s, _) = process(&tool(st, "bash", r#"{"command":"cargo test --all"}"#, "test result: ok. 3 passed", true));
        assert_eq!(s, State::default());
        let (_, a) = process(&end(serde_json::to_value(&s).unwrap(), false));
        assert!(a.is_empty());
    }

    #[test]
    fn failing_verify_keeps_dirty() {
        let st = json!({"dirty":true});
        let (s, _) = process(&tool(st.clone(), "bash", r#"{"command":"pytest"}"#, "1 failed, 2 passed", true));
        assert!(s.dirty);
        let (s, _) = process(&tool(st, "bash", r#"{"command":"npm test"}"#, "", false));
        assert!(s.dirty);
    }

    #[test]
    fn nudges_are_capped_then_released() {
        let mut st = json!({"dirty":true});
        for _ in 0..MAX_NUDGES {
            let (s, a) = process(&end(st, false));
            assert_eq!(a.len(), 1);
            st = serde_json::to_value(&s).unwrap();
        }
        let (s, a) = process(&end(st, false));
        assert!(a.is_empty());
        assert!(!s.dirty);
    }

    #[test]
    fn subagent_and_clean_sessions_are_left_alone() {
        assert!(process(&end(json!({"dirty":true}), true)).1.is_empty());
        assert!(process(&end(json!({}), false)).1.is_empty());
    }

    #[test]
    fn non_verify_command_does_not_clear() {
        let st = json!({"dirty":true});
        let (s, _) = process(&tool(st, "bash", r#"{"command":"ls -la"}"#, "ok", true));
        assert!(s.dirty);
    }

    #[test]
    fn doc_only_edits_do_not_mark_dirty() {
        let (s, _) = process(&tool(json!({}), "edit_file", r#"{"path":"README.md"}"#, "ok", true));
        assert!(!s.dirty);
        let patch = r#"{"input":"*** Begin Patch\n*** Update File: docs/a.md\n*** End Patch"}"#;
        let (s, _) = process(&tool(json!({}), "apply_patch", patch, "ok", true));
        assert!(!s.dirty);
    }

    #[test]
    fn code_edits_mark_dirty() {
        let (s, _) = process(&tool(json!({}), "edit_file", r#"{"path":"src/main.rs"}"#, "ok", true));
        assert!(s.dirty);
        let patch = r#"{"input":"*** Begin Patch\n*** Update File: a.md\n*** Update File: b.py\n*** End Patch"}"#;
        let (s, _) = process(&tool(json!({}), "apply_patch", patch, "ok", true));
        assert!(s.dirty);
    }

    #[test]
    fn project_without_verify_command_is_not_nudged() {
        let ev = json!({"point":"turn.end","state":{"dirty":true},"payload":{},
                        "runtime":{"cwd":"/nonexistent"}});
        let (s, a) = process(&ev);
        assert!(a.is_empty());
        assert!(!s.dirty);
    }
}
