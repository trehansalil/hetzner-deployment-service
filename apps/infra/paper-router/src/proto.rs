//! JSON-RPC helpers: which calls matter, id rewriting, SSE replies.
use serde::Deserialize;
use serde_json::{json, Value};

use crate::state::Lock;

pub const HEAVY: [&str; 3] = ["get_screenshot", "export", "export_combined_pdf"];
pub const DEAD_MARKERS: [&str; 4] = [
    "could not find paper",
    "target closed",
    "frame was detached",
    "render frame was disposed",
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Group {
    Heavy,
    Read,
    Edit,
}

impl Group {
    pub fn as_str(self) -> &'static str {
        match self {
            Group::Heavy => "heavy",
            Group::Read => "read",
            Group::Edit => "edit",
        }
    }
}

/// Same rule as the export shim. Unknown tools count as edits.
pub fn tool_group(name: &str) -> Group {
    if HEAVY.contains(&name) {
        Group::Heavy
    } else if ["get_", "list_", "find_", "export_jsx"]
        .iter()
        .any(|p| name.starts_with(p))
    {
        Group::Read
    } else {
        Group::Edit
    }
}

#[derive(Deserialize)]
struct Msg {
    method: Option<String>,
    id: Option<Value>,
    params: Option<Params>,
}

#[derive(Deserialize)]
struct Params {
    name: Option<String>,
    arguments: Option<Args>,
}

#[derive(Deserialize)]
struct Args {
    #[serde(rename = "fileId")]
    file_id: Option<Value>,
}

#[derive(Debug, PartialEq, Clone)]
pub struct Call {
    pub id: Value,
    pub name: String,
    pub file_id: Option<String>,
}

#[derive(Debug, PartialEq)]
pub enum Parsed {
    ToolCall(Call),
    Initialize,
    /// A body the router cannot treat as one plain tool call but that may hold an edit:
    /// a batch with edits, an edit without usable id or name, or a body it cannot read.
    Guarded(Lock),
    Other,
}

fn file_of(m: &Msg) -> Option<String> {
    let v = m.params.as_ref()?.arguments.as_ref()?.file_id.as_ref()?;
    match v {
        Value::String(s) if !s.is_empty() && s.len() <= 128 => Some(s.clone()),
        _ => None,
    }
}

/// Add what this message must exclude, if it may be an edit.
fn add_edit(m: &Msg, lk: &mut Lock) {
    if m.method.as_deref() != Some("tools/call") {
        return;
    }
    match m.params.as_ref().and_then(|p| p.name.as_deref()) {
        None => lk.global = true,
        Some(n) if tool_group(n) == Group::Edit => match file_of(m) {
            Some(f) => {
                lk.files.insert(f);
            }
            None => lk.global = true,
        },
        Some(_) => {}
    }
}

fn guarded(lk: Lock) -> Parsed {
    if lk.is_empty() {
        Parsed::Other
    } else if lk.global {
        Parsed::Guarded(Lock::global())
    } else {
        Parsed::Guarded(lk)
    }
}

/// A single tool call with id and name is `ToolCall`. Anything that may hold an edit but
/// is not that is `Guarded`. Notifications and other methods are `Other`.
pub fn parse(body: &[u8]) -> Parsed {
    match body.iter().find(|b| !b.is_ascii_whitespace()) {
        None => Parsed::Other,
        Some(b'{') => {
            let Ok(m) = serde_json::from_slice::<Msg>(body) else {
                return Parsed::Guarded(Lock::global());
            };
            match m.method.as_deref() {
                Some("initialize") => Parsed::Initialize,
                Some("tools/call") => {
                    let name = m.params.as_ref().and_then(|p| p.name.clone());
                    match (&m.id, name) {
                        (Some(id), Some(name)) => Parsed::ToolCall(Call {
                            id: id.clone(),
                            name,
                            file_id: file_of(&m),
                        }),
                        _ => {
                            let mut lk = Lock::default();
                            add_edit(&m, &mut lk);
                            guarded(lk)
                        }
                    }
                }
                _ => Parsed::Other,
            }
        }
        Some(b'[') => match serde_json::from_slice::<Vec<Msg>>(body) {
            Ok(items) => {
                let mut lk = Lock::default();
                for m in &items {
                    add_edit(m, &mut lk);
                }
                guarded(lk)
            }
            Err(_) => Parsed::Guarded(Lock::global()),
        },
        Some(_) => Parsed::Guarded(Lock::global()),
    }
}

pub fn params_of(body: &[u8]) -> Option<Value> {
    serde_json::from_slice::<Value>(body)
        .ok()?
        .get_mut("params")
        .map(Value::take)
}

pub fn is_sse(ctype: &str) -> bool {
    ctype.to_ascii_lowercase().contains("text/event-stream")
}

pub fn dead_text(raw: &[u8]) -> bool {
    let low = String::from_utf8_lossy(raw).to_lowercase();
    DEAD_MARKERS.iter().any(|m| low.contains(m))
}

/// The data of each SSE event: all `data:` lines of the event joined with newlines.
fn event_data(ev: &str) -> Option<String> {
    let lines: Vec<&str> = ev
        .split('\n')
        .filter_map(|l| l.strip_prefix("data:"))
        .map(|d| d.strip_prefix(' ').unwrap_or(d))
        .collect();
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

fn rewrite_event(ev: &str, old: &Value, new: &Value) -> String {
    let Some(data) = event_data(ev) else {
        return ev.to_string();
    };
    let Ok(mut v) = serde_json::from_str::<Value>(&data) else {
        return ev.to_string();
    };
    if v.get("id") != Some(old) {
        return ev.to_string();
    }
    v["id"] = new.clone();
    let mut out: Vec<String> = Vec::new();
    let mut put = false;
    for l in ev.split('\n') {
        if l.starts_with("data:") {
            if !put {
                out.push(format!("data: {v}"));
                put = true;
            }
        } else {
            out.push(l.to_string());
        }
    }
    out.join("\n")
}

/// Replace the id of the reply object that carries `old` with `new`.
/// Other SSE events and other objects stay as they are. An event may have several
/// `data:` lines; they count as one message.
pub fn rewrite_id(raw: &[u8], sse: bool, old: &Value, new: &Value) -> Vec<u8> {
    if sse {
        let text = String::from_utf8_lossy(raw).replace("\r\n", "\n");
        let evs: Vec<String> = text
            .split("\n\n")
            .map(|ev| rewrite_event(ev, old, new))
            .collect();
        evs.join("\n\n").into_bytes()
    } else {
        match serde_json::from_slice::<Value>(raw) {
            Ok(mut v) if v.get("id") == Some(old) => {
                v["id"] = new.clone();
                v.to_string().into_bytes()
            }
            _ => raw.to_vec(),
        }
    }
}

/// First JSON-RPC reply object (has result or error) in a JSON or SSE body.
pub fn find_response(raw: &[u8], sse: bool) -> Option<Value> {
    let is_reply = |v: &Value| v.get("result").is_some() || v.get("error").is_some();
    if sse {
        String::from_utf8_lossy(raw)
            .replace("\r\n", "\n")
            .split("\n\n")
            .filter_map(event_data)
            .filter_map(|d| serde_json::from_str::<Value>(&d).ok())
            .find(is_reply)
    } else {
        serde_json::from_slice::<Value>(raw).ok().filter(is_reply)
    }
}

pub fn is_error_result(v: &Value) -> bool {
    v.get("error").is_some() || v.pointer("/result/isError") == Some(&Value::Bool(true))
}

pub fn error_result(id: &Value, text: &str) -> Vec<u8> {
    json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":text}],"isError":true}})
        .to_string()
        .into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups() {
        assert_eq!(tool_group("get_screenshot"), Group::Heavy);
        assert_eq!(tool_group("export"), Group::Heavy);
        assert_eq!(tool_group("export_combined_pdf"), Group::Heavy);
        assert_eq!(tool_group("export_jsx"), Group::Read);
        assert_eq!(tool_group("get_node_info"), Group::Read);
        assert_eq!(tool_group("find_nodes"), Group::Read);
        assert_eq!(tool_group("write_jsx"), Group::Edit);
        assert_eq!(tool_group("something_new"), Group::Edit);
    }

    #[test]
    fn parse_calls() {
        let b = br#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"write_jsx","arguments":{"fileId":"F1","jsx":"<p/>"}}}"#;
        assert_eq!(
            parse(b),
            Parsed::ToolCall(Call {
                id: json!(7),
                name: "write_jsx".into(),
                file_id: Some("F1".into())
            })
        );
        let b = br#"{"jsonrpc":"2.0","id":"a","method":"tools/call","params":{"name":"list_resources","arguments":{}}}"#;
        assert_eq!(
            parse(b),
            Parsed::ToolCall(Call {
                id: json!("a"),
                name: "list_resources".into(),
                file_id: None
            })
        );
        assert_eq!(
            parse(br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"x":1}}"#),
            Parsed::Initialize
        );
        assert_eq!(
            parse(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#),
            Parsed::Other
        );
    }

    #[test]
    fn batches_and_junk_are_other() {
        // a batch without edits needs no turn
        assert_eq!(
            parse(br#"[{"method":"tools/call","id":1,"params":{"name":"export"}}]"#),
            Parsed::Other
        );
        assert_eq!(parse(b""), Parsed::Other);
        // a read without an id is a notification
        assert_eq!(
            parse(br#"{"method":"tools/call","params":{"name":"export"}}"#),
            Parsed::Other
        );
    }

    #[test]
    fn edits_that_are_not_plain_calls_are_guarded() {
        let two = parse(
            br#"[{"method":"tools/call","id":1,"params":{"name":"write_jsx","arguments":{"fileId":"B"}}},
                 {"method":"tools/call","id":2,"params":{"name":"write_jsx","arguments":{"fileId":"A"}}},
                 {"method":"tools/call","id":3,"params":{"name":"get_node_info","arguments":{"fileId":"C"}}}]"#,
        );
        let Parsed::Guarded(lk) = two else {
            panic!("not guarded")
        };
        assert!(!lk.global);
        assert_eq!(lk.files.iter().cloned().collect::<Vec<_>>(), ["A", "B"]);
        // an edit without a file in a batch makes it global
        assert_eq!(
            parse(
                br#"[{"method":"tools/call","id":1,"params":{"name":"write_jsx","arguments":{}}}]"#
            ),
            Parsed::Guarded(Lock::global())
        );
        // unreadable bodies, and edits without id or name
        assert_eq!(parse(b"not json"), Parsed::Guarded(Lock::global()));
        assert_eq!(parse(b"{oops"), Parsed::Guarded(Lock::global()));
        assert_eq!(
            parse(br#"{"method":"tools/call","params":{"name":"write_jsx","arguments":{"fileId":"F"}}}"#),
            Parsed::Guarded(Lock::file("F"))
        );
        assert_eq!(
            parse(br#"{"method":"tools/call","id":1,"params":{"arguments":{}}}"#),
            Parsed::Guarded(Lock::global())
        );
        // an edit with a broken fileId is global
        assert_eq!(
            parse(br#"{"method":"tools/call","id":1,"params":{"name":"write_jsx","arguments":{"fileId":7}}}"#),
            Parsed::ToolCall(Call {
                id: json!(1),
                name: "write_jsx".into(),
                file_id: None
            })
        );
    }

    #[test]
    fn rewrite_json() {
        let raw = br#"{"jsonrpc":"2.0","id":99,"result":{"a":1}}"#;
        let out = rewrite_id(raw, false, &json!(99), &json!("client-1"));
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["id"], json!("client-1"));
        assert_eq!(v["result"]["a"], json!(1));
        // other id stays
        let out = rewrite_id(raw, false, &json!(5), &json!(6));
        assert_eq!(out, raw.to_vec());
    }

    #[test]
    fn rewrite_sse() {
        let raw = b"event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\nevent: message\ndata: {\"id\":99,\"result\":{}}\n\n";
        let out = String::from_utf8(rewrite_id(raw, true, &json!(99), &json!(3))).unwrap();
        assert!(out.contains("\"id\":3"), "{out}");
        assert!(out.contains("notifications/progress"));
        assert!(out.starts_with("event: message\n"));
        assert!(out.ends_with("\n\n"));
    }

    #[test]
    fn rewrite_multi_line_and_exact_ids() {
        // several data lines are one message
        let raw =
            b"event: message\ndata: {\ndata:   \"id\": 99,\ndata:   \"result\": {}\ndata: }\n\n";
        let out = String::from_utf8(rewrite_id(raw, true, &json!(99), &json!("client-9"))).unwrap();
        assert!(out.contains("\"id\":\"client-9\""), "{out}");
        assert!(!out.contains("99"), "{out}");
        assert!(out.starts_with("event: message\ndata: {"));
        // a client id larger than u64 keeps every digit
        let big: Value = serde_json::from_str("123456789012345678901234567890").unwrap();
        let out = rewrite_id(br#"{"id":99,"result":{}}"#, false, &json!(99), &big);
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("123456789012345678901234567890"));
        let out = rewrite_id(
            b"data: {\"id\":99,\"result\":{}}\n\n",
            true,
            &json!(99),
            &big,
        );
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("123456789012345678901234567890"));
        // the reply finder reads multi-line events too
        assert!(find_response(raw, true).is_some());
    }

    #[test]
    fn find_and_error() {
        let raw = b"event: message\ndata: {\"id\":1,\"result\":{\"isError\":true}}\n\n";
        let v = find_response(raw, true).unwrap();
        assert!(is_error_result(&v));
        let ok = find_response(br#"{"id":1,"result":{"content":[]}}"#, false).unwrap();
        assert!(!is_error_result(&ok));
        assert!(find_response(b"data: nope\n", true).is_none());
    }

    #[test]
    fn dead() {
        assert!(dead_text(b"{\"text\":\"Could not find Paper window\"}"));
        assert!(!dead_text(b"{\"text\":\"fine\"}"));
    }

    #[test]
    fn params() {
        let p = params_of(br#"{"id":1,"params":{"name":"export"}}"#).unwrap();
        assert_eq!(p["name"], json!("export"));
    }
}
