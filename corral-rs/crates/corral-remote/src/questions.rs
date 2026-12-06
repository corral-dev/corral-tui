//! Interactive question detection and answering for remote clients
//! (`session.prompts` and `input.question`), matching legacy Python
//! `corral.remote.questions` and Apple `PromptModels.swift`.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use serde_json::{json, Value};

#[derive(Clone, Debug)]
pub struct QuestionSession {
    pub key: String,
    pub runtime: String,
    pub id: String,
    pub cwd: String,
    pub path: String,
    pub pane: Option<String>,
}

/// Returns true when a terminal footer line looks like an interactive
/// Claude/Codex/OpenCode question picker.
pub fn footer_shows_picker(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("enter to select")
        || lower.contains("space to toggle")
        || lower.contains("↑/↓ to navigate")
        || lower.contains("tab/arrow keys")
        || lower.contains("type something")
        || lower.contains("submit answer")
}

/// Extracts pending interactive prompts from OpenCode form API or rich transcript messages.
pub fn pending_prompts(session: &QuestionSession, messages: &[Value]) -> Vec<Value> {
    let rt = session.runtime.to_ascii_lowercase();
    if rt == "opencode" {
        let oc = opencode_pending_prompts(&session.id);
        if !oc.is_empty() {
            return oc;
        }
    }
    let mut out = Vec::new();
    let blocks_input = matches!(rt.as_str(), "claude" | "codex");

    for msg in messages.iter().rev().take(4) {
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(tools) = msg.get("tools").and_then(Value::as_array) else {
            continue;
        };
        for tool in tools {
            if tool.get("kind").and_then(Value::as_str) != Some("question") {
                continue;
            }
            let status = tool.get("status").and_then(Value::as_str).unwrap_or("");
            if status != "running" && status != "pending" {
                continue;
            }
            let base_id = tool
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("q-0");
            let name = tool
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("AskUserQuestion");
            let summary = tool.get("summary").and_then(Value::as_str).unwrap_or("");
            let detail = tool.get("detail").and_then(Value::as_str).unwrap_or("");
            let input = tool.get("input").unwrap_or(&Value::Null);

            if let Some(questions) = input.get("questions").and_then(Value::as_array) {
                for (idx, q) in questions.iter().enumerate() {
                    let qid = q
                        .get("id")
                        .or_else(|| q.get("question_id"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("{base_id}:{idx}"));
                    let prompt_text = q
                        .get("question")
                        .or_else(|| q.get("prompt"))
                        .and_then(Value::as_str)
                        .unwrap_or(summary);
                    let header = q.get("header").and_then(Value::as_str).unwrap_or("");
                    let multi_select = q
                        .get("multiSelect")
                        .or_else(|| q.get("multi_select"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let allow_custom = q
                        .get("allowCustom")
                        .or_else(|| q.get("allow_custom"))
                        .or_else(|| q.get("custom"))
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    let is_secret = q
                        .get("isSecret")
                        .or_else(|| q.get("is_secret"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);

                    let mut options: Vec<String> = Vec::new();
                    let mut option_details: Vec<Value> = Vec::new();
                    let mut has_preview = false;
                    if let Some(opts) = q.get("options").and_then(Value::as_array) {
                        for opt in opts {
                            if let Some(s) = opt.as_str() {
                                options.push(s.to_string());
                                option_details.push(json!({ "label": s }));
                            } else if let Some(obj) = opt.as_object() {
                                let label = obj
                                    .get("label")
                                    .or_else(|| obj.get("title"))
                                    .or_else(|| obj.get("value"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                if label.is_empty() {
                                    continue;
                                }
                                let desc =
                                    obj.get("description").and_then(Value::as_str).unwrap_or("");
                                let preview = obj
                                    .get("preview")
                                    .or_else(|| obj.get("markdown"))
                                    .and_then(Value::as_str);
                                if preview.is_some() {
                                    has_preview = true;
                                }
                                options.push(label.clone());
                                let mut row = json!({ "label": label });
                                if !desc.is_empty() {
                                    row["description"] = json!(desc);
                                }
                                if let Some(p) = preview {
                                    row["markdown"] = json!(p);
                                }
                                option_details.push(row);
                            }
                        }
                    }
                    let custom_needs_choice = q
                        .get("custom_needs_choice")
                        .and_then(Value::as_bool)
                        .unwrap_or(has_preview);
                    out.push(json!({
                        "id": qid,
                        "request_id": base_id,
                        "question_id": qid,
                        "name": name,
                        "summary": if summary.is_empty() { prompt_text } else { summary },
                        "detail": if detail.is_empty() { prompt_text } else { detail },
                        "prompt": prompt_text,
                        "header": header,
                        "options": options,
                        "option_details": option_details,
                        "multi_select": multi_select,
                        "allow_custom": allow_custom,
                        "custom_needs_choice": custom_needs_choice,
                        "is_secret": is_secret,
                        "blocks_input": blocks_input,
                    }));
                }
                continue;
            }

            let options: Vec<String> = tool
                .get("options")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| {
                            v.as_str().map(str::to_string).or_else(|| {
                                v.get("label").and_then(Value::as_str).map(str::to_string)
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let option_details: Vec<Value> = options
                .iter()
                .map(|label| json!({ "label": label }))
                .collect();
            let prompt_text = if !detail.is_empty() { detail } else { summary };
            out.push(json!({
                "id": base_id,
                "request_id": base_id,
                "question_id": base_id,
                "name": name,
                "summary": summary,
                "detail": detail,
                "prompt": prompt_text,
                "header": "",
                "options": options,
                "option_details": option_details,
                "multi_select": false,
                "allow_custom": true,
                "custom_needs_choice": false,
                "is_secret": false,
                "blocks_input": blocks_input,
            }));
        }
        if !out.is_empty() {
            break;
        }
    }

    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeliveryStep {
    Keys(Vec<String>),
    SubmitText(String),
    PasteText(String),
}

/// Computes a pure terminal keystroke plan for answering `prompts` with `answers`.
pub fn build_keystroke_plan(prompts: &[Value], answers: &Value) -> Vec<DeliveryStep> {
    let mut steps = Vec::new();
    let Some(ans_arr) = answers.as_array() else {
        return steps;
    };
    if ans_arr.is_empty() {
        return steps;
    }

    for (idx, ans) in ans_arr.iter().enumerate() {
        let qid = ans.get("question_id").and_then(Value::as_str).unwrap_or("");
        let prompt = prompts
            .iter()
            .find(|p| {
                !qid.is_empty()
                    && (p.get("question_id").and_then(Value::as_str) == Some(qid)
                        || p.get("id").and_then(Value::as_str) == Some(qid))
            })
            .or_else(|| prompts.get(idx));

        let selected: Vec<String> = ans
            .get("selected")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let custom_text = ans
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");

        let options: Vec<String> = prompt
            .and_then(|p| p.get("options"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let multi = prompt
            .and_then(|p| p.get("multi_select"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if multi && !options.is_empty() {
            let wanted: HashSet<String> = selected.iter().map(|s| s.to_ascii_lowercase()).collect();
            for (opt_idx, opt) in options.iter().enumerate() {
                if opt_idx > 0 {
                    steps.push(DeliveryStep::Keys(vec!["Down".to_string()]));
                }
                if wanted.contains(&opt.to_ascii_lowercase()) {
                    steps.push(DeliveryStep::Keys(vec!["Space".to_string()]));
                }
            }
            if !custom_text.is_empty() {
                steps.push(DeliveryStep::Keys(vec!["Down".to_string()]));
                steps.push(DeliveryStep::PasteText(custom_text.to_string()));
            }
            steps.push(DeliveryStep::Keys(vec!["Enter".to_string()]));
        } else if !selected.is_empty() && !options.is_empty() {
            let target = &selected[0];
            if let Some(pos) = options.iter().position(|o| o.eq_ignore_ascii_case(target)) {
                if pos > 0 {
                    steps.push(DeliveryStep::Keys(vec!["Down".to_string(); pos]));
                }
                steps.push(DeliveryStep::Keys(vec!["Enter".to_string()]));
            } else {
                steps.push(DeliveryStep::SubmitText(target.clone()));
            }
            if !custom_text.is_empty() {
                steps.push(DeliveryStep::SubmitText(custom_text.to_string()));
            }
        } else if !custom_text.is_empty() {
            if !options.is_empty() {
                steps.push(DeliveryStep::Keys(vec!["Down".to_string(); options.len()]));
            }
            steps.push(DeliveryStep::SubmitText(custom_text.to_string()));
        } else if !selected.is_empty() {
            steps.push(DeliveryStep::SubmitText(selected.join(", ")));
        }
    }

    steps
}

fn parse_opencode_forms_to_prompts(forms: &[Value]) -> Vec<Value> {
    for form in forms {
        let is_question = form
            .get("metadata")
            .and_then(|m| m.get("kind"))
            .and_then(Value::as_str)
            == Some("question");
        if !is_question {
            continue;
        }
        let req_id = form.get("id").and_then(Value::as_str).unwrap_or("");
        let Some(fields) = form.get("fields").and_then(Value::as_array) else {
            continue;
        };
        let mut out = Vec::new();
        for (idx, field) in fields.iter().enumerate() {
            let ftype = field.get("type").and_then(Value::as_str).unwrap_or("");
            if !matches!(ftype, "string" | "multiselect") {
                out.clear();
                break;
            }
            let qid = field
                .get("key")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| idx.to_string());
            let prompt_text = field
                .get("description")
                .or_else(|| field.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let title = field.get("title").and_then(Value::as_str).unwrap_or("");
            let header = if title == prompt_text { "" } else { title };
            let allow_custom = field.get("custom").and_then(Value::as_bool) != Some(false);
            let mut options = Vec::new();
            let mut option_details = Vec::new();
            if let Some(opts) = field.get("options").and_then(Value::as_array) {
                for opt in opts {
                    let Some(label) = opt
                        .get("label")
                        .or_else(|| opt.get("value"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    options.push(label.to_string());
                    let mut row = json!({ "label": label });
                    if let Some(desc) = opt.get("description").and_then(Value::as_str) {
                        if !desc.is_empty() {
                            row["description"] = json!(desc);
                        }
                    }
                    if let Some(val) = opt.get("value") {
                        row["value"] = val.clone();
                    }
                    option_details.push(row);
                }
            }
            out.push(json!({
                "id": qid,
                "request_id": req_id,
                "question_id": qid,
                "name": "question",
                "summary": prompt_text,
                "detail": prompt_text,
                "prompt": prompt_text,
                "header": header,
                "options": options,
                "option_details": option_details,
                "multi_select": ftype == "multiselect",
                "allow_custom": allow_custom,
                "custom_needs_choice": false,
                "is_secret": false,
                "blocks_input": false,
            }));
        }
        if !out.is_empty() {
            return out;
        }
    }
    Vec::new()
}

fn opencode_pending_prompts(session_id: &str) -> Vec<Value> {
    if session_id.trim().is_empty() {
        return Vec::new();
    }
    if let Ok(out) = std::process::Command::new("opencode")
        .args(["api", "GET", &format!("/api/session/{session_id}/form")])
        .output()
    {
        if out.status.success() {
            if let Ok(parsed) = serde_json::from_slice::<Value>(&out.stdout) {
                if let Some(forms) = parsed.get("data").and_then(Value::as_array) {
                    return parse_opencode_forms_to_prompts(forms);
                }
            }
        }
    }
    Vec::new()
}

fn try_opencode_http_answer(request_id: &str, answers: &Value) -> bool {
    let Ok(port_str) = std::env::var("OPENCODE_PORT") else {
        return false;
    };
    let Ok(port) = port_str.trim().parse::<u16>() else {
        return false;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_secs(2),
    ) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let body = json!({ "request_id": request_id, "answers": answers }).to_string();
    let req = format!(
        "POST /question/{request_id}/reply HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut resp = [0u8; 64];
    let n = stream.read(&mut resp).unwrap_or(0);
    let head = String::from_utf8_lossy(&resp[..n]);
    head.starts_with("HTTP/1.1 2") || head.starts_with("HTTP/1.0 2")
}

/// Answers a pending interactive prompt via OpenCode HTTP API or terminal keystrokes.
pub fn answer(
    session: &QuestionSession,
    prompts: &[Value],
    request_id: &str,
    answers: &Value,
) -> Value {
    let req_id = request_id.trim();
    if !req_id.is_empty() {
        let matches = prompts.iter().any(|p| {
            p.get("request_id").and_then(Value::as_str) == Some(req_id)
                || p.get("id").and_then(Value::as_str) == Some(req_id)
        });
        if !matches {
            return json!({
                "ok": false,
                "status": "stale",
                "detail": "prompt request_id no longer matches active question",
            });
        }
    }

    if session.runtime.eq_ignore_ascii_case("opencode")
        && !req_id.is_empty()
        && try_opencode_http_answer(req_id, answers)
    {
        return json!({ "ok": true, "status": "delivered" });
    }

    let Some(pane) = session.pane.as_deref().filter(|s| !s.is_empty()) else {
        return json!({
            "ok": false,
            "status": "unavailable",
            "detail": "session is not hosted in tmux",
        });
    };

    let plan = build_keystroke_plan(prompts, answers);
    if plan.is_empty() {
        return json!({
            "ok": false,
            "status": "unavailable",
            "detail": "no answer content provided",
        });
    }

    let backend = corral_core::control::bound_asc_backend(pane);
    for step in plan {
        let res = match step {
            DeliveryStep::Keys(keys) => {
                let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
                backend.send_keys(pane, &refs)
            }
            DeliveryStep::SubmitText(text) => backend.submit_text(pane, &text, true),
            DeliveryStep::PasteText(text) => backend.paste_text(pane, &text),
        };
        if let Err(e) = res {
            return json!({
                "ok": false,
                "status": "unavailable",
                "detail": e.message,
            });
        }
    }

    json!({
        "ok": true,
        "status": "delivered",
        "pane": pane,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_session() -> QuestionSession {
        QuestionSession {
            key: "claude:abc".into(),
            runtime: "claude".into(),
            id: "abc".into(),
            cwd: "/tmp".into(),
            path: "/tmp/abc.jsonl".into(),
            pane: None,
        }
    }

    #[test]
    fn detects_structured_claude_questions() {
        let msgs = vec![json!({
            "role": "assistant",
            "tools": [{
                "id": "toolu_123",
                "kind": "question",
                "status": "running",
                "name": "AskUserQuestion",
                "summary": "Choose deploy target",
                "input": {
                    "questions": [{
                        "header": "Target",
                        "question": "Which environment?",
                        "multiSelect": false,
                        "options": [
                            {"label": "Staging", "description": "Safe test env"},
                            {"label": "Production", "description": "Live traffic"}
                        ]
                    }]
                }
            }]
        })];
        let prompts = pending_prompts(&sample_session(), &msgs);
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0]["request_id"], "toolu_123");
        assert_eq!(prompts[0]["header"], "Target");
        assert_eq!(prompts[0]["options"], json!(["Staging", "Production"]));
        assert_eq!(prompts[0]["option_details"].as_array().unwrap().len(), 2);
        assert_eq!(prompts[0]["blocks_input"], true);
    }

    #[test]
    fn stale_request_id_rejected() {
        let prompts = vec![json!({
            "id": "toolu_1:0",
            "request_id": "toolu_1",
            "question_id": "toolu_1:0",
            "options": ["Yes", "No"],
        })];
        let resp = answer(
            &sample_session(),
            &prompts,
            "toolu_old",
            &json!([{ "question_id": "toolu_1:0", "selected": ["Yes"] }]),
        );
        assert_eq!(resp["status"], "stale");
    }

    #[test]
    fn builds_keystroke_plan_for_single_select() {
        let prompts = vec![json!({
            "id": "q1",
            "request_id": "req1",
            "question_id": "q1",
            "options": ["Alpha", "Beta", "Gamma"],
            "multi_select": false,
        })];
        let plan = build_keystroke_plan(
            &prompts,
            &json!([{ "question_id": "q1", "selected": ["Beta"], "text": "" }]),
        );
        assert_eq!(
            plan,
            vec![
                DeliveryStep::Keys(vec!["Down".into()]),
                DeliveryStep::Keys(vec!["Enter".into()]),
            ]
        );
    }

    #[test]
    fn footer_picker_detection_matches_known_hints() {
        assert!(footer_shows_picker("↑/↓ to navigate · Enter to select"));
        assert!(!footer_shows_picker("Ready for input"));
    }

    #[test]
    fn parses_opencode_form_into_prompt_rows() {
        let forms = vec![json!({
            "id": "form_1",
            "metadata": { "kind": "question" },
            "fields": [{
                "key": "target",
                "type": "multiselect",
                "title": "Targets",
                "description": "Select targets to deploy",
                "custom": false,
                "options": [
                    { "label": "iOS", "value": "ios", "description": "iPhone client" },
                    { "label": "macOS", "value": "macos" }
                ]
            }]
        })];
        let rows = parse_opencode_forms_to_prompts(&forms);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["request_id"], "form_1");
        assert_eq!(rows[0]["question_id"], "target");
        assert_eq!(rows[0]["multi_select"], true);
        assert_eq!(rows[0]["allow_custom"], false);
        assert_eq!(rows[0]["options"], json!(["iOS", "macOS"]));
    }
}
