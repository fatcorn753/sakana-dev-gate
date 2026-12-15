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

/// heredoc の本文を取り除く(本文中の `>` を書き込みと誤認しないため)。
fn strip_heredocs(command: &str) -> String {
    let mut out = String::new();
    let mut end: Option<String> = None;
    for line in command.lines() {
        if let Some(delim) = &end {
            if line.trim() == delim {
                end = None;
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
        if let Some(pos) = line.find("<<") {
            let rest = line[pos + 2..].trim_start_matches('-').trim_start();
            let delim: String = rest
                .trim_start_matches(['\'', '"'])
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if !delim.is_empty() {
                end = Some(delim);
            }
        }
    }
    out
}

/// コマンドの区切り(`;` `&&` `||` `|` 改行)でクォートを考慮して分け、各区間を単語に分ける。
/// リダイレクト(`>` `>>` `&>`)は ">" / ">>" の単語として返す。`2>` や `>&` は書き込み先ではないので捨てる。
fn split_segments(command: &str) -> Vec<Vec<String>> {
    let mut segs: Vec<Vec<String>> = vec![Vec::new()];
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();
    let mut push = |cur: &mut String, segs: &mut Vec<Vec<String>>| {
        if !cur.is_empty() {
            segs.last_mut().unwrap().push(std::mem::take(cur));
        }
    };
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if c == '\\' && q == '"' {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            } else {
                cur.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '\\' => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            c if c.is_whitespace() && c != '\n' => push(&mut cur, &mut segs),
            '\n' | ';' | '|' => {
                push(&mut cur, &mut segs);
                if segs.last().map_or(false, |s| !s.is_empty()) {
                    segs.push(Vec::new());
                }
                while chars.peek() == Some(&'|') {
                    chars.next();
                }
            }
            '&' => {
                if chars.peek() == Some(&'&') {
                    chars.next();
                    push(&mut cur, &mut segs);
                    segs.push(Vec::new());
                } else if chars.peek() == Some(&'>') {
                    // `&>` と `&>>`: 標準出力と標準エラーをファイルへ
                    chars.next();
                    let append = chars.peek() == Some(&'>');
                    if append {
                        chars.next();
                    }
                    push(&mut cur, &mut segs);
                    segs.last_mut().unwrap().push(if append { OP_APPEND } else { OP_WRITE }.to_string());
                } else {
                    cur.push(c);
                }
            }
            '>' => {
                // 直前が数字だけの単語なら fd 指定(`2>`)。標準エラーなどは書き込み先として数えない。
                let fd = !cur.is_empty() && cur.chars().all(|d| d.is_ascii_digit());
                let append = chars.peek() == Some(&'>');
                if append {
                    chars.next();
                }
                let dup = chars.peek() == Some(&'&');
                if fd || dup {
                    cur.clear();
                    if dup {
                        chars.next();
                        // `>&2` などの宛先は読み捨てる
                        while chars.peek().map_or(false, |d| d.is_ascii_digit() || *d == '-') {
                            chars.next();
                        }
                    } else {
                        segs.last_mut().unwrap().push(OP_ERR.to_string());
                    }
                } else {
                    push(&mut cur, &mut segs);
                    segs.last_mut().unwrap().push(if append { OP_APPEND } else { OP_WRITE }.to_string());
                }
            }
            _ => cur.push(c),
        }
    }
    push(&mut cur, &mut segs);
    segs.into_iter().filter(|s| !s.is_empty()).collect()
}

/// リダイレクト演算子の印。クォート内の文字としての `>` と区別するため、通常の文字列とは別の値にする。
const OP_WRITE: &str = "\u{0}>";
const OP_APPEND: &str = "\u{0}>>";
const OP_ERR: &str = "\u{0}2>";

/// 検証の対象にならない書き込み先(デバイス・一時領域)。
fn is_scratch(path: &str) -> bool {
    ["/dev/", "/tmp/", "/private/tmp/", "/var/folders/", "/private/var/folders/"]
        .iter()
        .any(|p| path.starts_with(p))
}

/// `bash` コマンドが書き換えるファイルを推定する(`>` `>>` `tee` `sed -i` `perl -i` `cp` `mv`)。
/// 推定できないもの(`python script.py` が書くファイルなど)は拾えない。
pub fn bash_written_paths(command: &str) -> Vec<String> {
    let cleaned = strip_heredocs(command);
    let mut paths = Vec::new();
    for words in split_segments(&cleaned) {
        let mut i = 0;
        while i < words.len() {
            if (words[i] == OP_WRITE || words[i] == OP_APPEND) && i + 1 < words.len() {
                paths.push(words[i + 1].clone());
                i += 2;
                continue;
            }
            if words[i] == OP_ERR {
                i += 2; // 標準エラーの出力先は数えない
                continue;
            }
            i += 1;
        }
        // リダイレクトの宛先を除いた引数列
        let mut plain: Vec<&str> = Vec::new();
        let mut skip = false;
        for w in &words {
            if skip {
                skip = false;
                continue;
            }
            if w == OP_WRITE || w == OP_APPEND || w == OP_ERR {
                skip = true;
                continue;
            }
            plain.push(w);
        }
        let Some(&cmd) = plain.first() else { continue };
        let cmd = cmd.rsplit('/').next().unwrap_or(cmd);
        let rest = &plain[1..];
        match cmd {
            "tee" => paths.extend(rest.iter().filter(|w| !w.starts_with('-')).map(|w| w.to_string())),
            "cp" | "mv" => {
                let operands: Vec<&&str> = rest.iter().filter(|w| !w.starts_with('-')).collect();
                if operands.len() >= 2 {
                    paths.push(operands[operands.len() - 1].to_string());
                }
            }
            "sed" | "perl" => {
                let in_place = rest.iter().any(|w| {
                    *w == "--in-place"
                        || w.starts_with("--in-place=")
                        || (w.starts_with('-') && !w.starts_with("--") && (if cmd == "sed" { w[1..].starts_with('i') } else { w.contains('i') }))
                });
                if in_place {
                    let mut script_seen = false;
                    let mut k = 0;
                    let mut files: Vec<String> = Vec::new();
                    while k < rest.len() {
                        let w = rest[k];
                        if w == "-e" || w == "-f" {
                            script_seen = true;
                            k += 2;
                            continue;
                        }
                        if w.starts_with('-') {
                            // `-pi -e '...'` のように -e が別にあるとき、スクリプトは -e の次
                            if w.ends_with('e') && w.len() > 1 && cmd == "perl" {
                                script_seen = true;
                                k += 2;
                                continue;
                            }
                            k += 1;
                            continue;
                        }
                        if !script_seen {
                            script_seen = true;
                        } else {
                            files.push(w.to_string());
                        }
                        k += 1;
                    }
                    paths.extend(files);
                }
            }
            _ => {}
        }
    }
    paths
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
        } else if success {
            // `bash` 経由の書き換え。ドキュメント・一時領域だけなら無視する。
            let written = bash_written_paths(&cmd);
            if written.iter().any(|p| !is_non_code(p) && !is_scratch(p)) {
                state.dirty = true;
                state.nudges = 0;
            }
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

    fn paths(c: &str) -> Vec<String> { bash_written_paths(c) }
    fn sv(v: &[&str]) -> Vec<String> { v.iter().map(|s| s.to_string()).collect() }

    #[test]
    fn bash_redirect_targets() {
        assert_eq!(paths("echo hi > src/a.rs"), sv(&["src/a.rs"]));
        assert_eq!(paths("echo hi >> src/a.rs"), sv(&["src/a.rs"]));
        assert_eq!(paths("cat x &> out.rs"), sv(&["out.rs"]));
        assert!(paths("cargo build 2>&1 | tail -3").is_empty());
        assert!(paths("ls 2>/dev/null").is_empty());
        assert!(paths("echo a > /dev/null").contains(&"/dev/null".to_string()));
        assert!(paths("echo '>' and \"a > b\"").is_empty());
    }

    #[test]
    fn bash_heredoc_body_is_ignored() {
        let c = "cat > src/a.py <<'EOF'\nif x > 1:\n    y = a >> 2\nEOF\npython3 src/a.py";
        assert_eq!(paths(c), sv(&["src/a.py"]));
    }

    #[test]
    fn bash_sed_perl_tee_cp_mv() {
        assert_eq!(paths("sed -i 's/a/b/' src/a.rs src/b.rs"), sv(&["src/a.rs", "src/b.rs"]));
        assert_eq!(paths("sed -i.bak -e 's/a/b/' a.py"), sv(&["a.py"]));
        assert_eq!(paths("sed -i '' 's/a/b/' src/a.py"), sv(&["src/a.py"])); // macOS 形式
        assert!(paths("sed -n '1,9p' a.py").is_empty());
        assert_eq!(paths("perl -pi -e 's/a/b/' a.py"), sv(&["a.py"]));
        assert!(paths("perl -ne 'print' a.py").is_empty());
        assert_eq!(paths("echo x | tee -a log.txt app.py"), sv(&["log.txt", "app.py"]));
        assert_eq!(paths("cp a.rs b.rs"), sv(&["b.rs"]));
        assert_eq!(paths("mv -f a.rs dir/b.rs"), sv(&["dir/b.rs"]));
        assert_eq!(paths("cd x && sed -i 's/a/b/' f.go; ls"), sv(&["f.go"]));
    }

    #[test]
    fn bash_write_marks_dirty_unless_doc_or_scratch() {
        let run = |cmd: &str| {
            let input = serde_json::to_string(&json!({"command": cmd})).unwrap();
            on_tool_after(State::default(), "bash", &input, "", true).dirty
        };
        assert!(run("sed -i 's/a/b/' src/main.rs"));
        assert!(run("echo x >> app.py"));
        assert!(!run("echo x >> README.md"));
        assert!(!run("echo x > /tmp/scratch.py"));
        assert!(!run("grep foo src/a.rs"));
        assert!(!run("cargo build 2>&1 | tail"));
    }

    #[test]
    fn bash_verify_with_redirect_stays_clean() {
        let input = serde_json::to_string(&json!({"command": "cargo test > result.json"})).unwrap();
        let dirty = State { dirty: true, nudges: 0 };
        assert!(!on_tool_after(dirty, "bash", &input, "test result: ok", true).dirty);
    }
}
