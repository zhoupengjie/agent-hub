// Codex hook events as a session's doing, with the turn they belong to.
//
// Codex runs its hooks as commands (an app's own program, which hands each
// event to the app's port). What differs from Claude Code: the shell tool is
// Bash and every edit is apply_patch (the patch is tool_input.command,
// which OpenCode's patch tool takes too: patched); a command that fails gets
// a PostToolUse as one that worked, its failure only in Codex's own record of
// the session (command_failed); a request to approve is Codex's own to
// answer where the person let it (auto_reviewed); a failed request gets no Stop; Interrupt is the person stopping
// a turn. Each step's hooks may run in the background, so one can arrive
// after its turn is over: the turn id tells it apart. Its desktop app asks
// a model things of its own accord too (a suggested next message for the
// person), as turns with prompts of their own: no doing of the person's.
use std::collections::VecDeque;
use std::sync::Mutex;

use serde_json::Value;

use crate::event::{given, Agent, AgentEvent, AnswerIn, Call, Kind, Wait, What};
use crate::s;
use crate::text::{absolute, tail};

// What the desktop app's own requests begin with ("This is an app-generated
// request for a suggested next user message…", zhoupengjie/Wakuwaku#74).
const APP_GENERATED: &str = "This is an app-generated request";

// The headings the desktop app puts the person's words under, after the
// files they mentioned or pasted, the comments and the text they picked.
const MY_REQUEST: [&str; 2] = ["## My request:", "## My request for Codex:"];

// The person's words in a prompt Codex hands its UserPromptSubmit hook:
// what follows its last "## My request:" heading, as the desktop app reads
// it; the whole prompt where there is none.
pub fn person_words(prompt: &str) -> &str {
    match MY_REQUEST.iter().filter_map(|h| prompt.rfind(h).map(|at| at + h.len())).max() {
        Some(at) => prompt[at..].trim(),
        None => prompt,
    }
}

fn is_app_generated(prompt: &str) -> bool {
    person_words(prompt).trim_start().starts_with(APP_GENERATED)
}

// The app's own turns (their steps and ending change nothing either), the
// sessions it began for them alone (nothing of theirs counts until the
// person speaks in one), and the sessions the person spoke in: the latest
// KEPT of each, for as long as the app reading them runs.
struct Seen {
    app_turns: VecDeque<String>,
    app_sessions: VecDeque<String>,
    persons: VecDeque<String>,
}

const KEPT: usize = 64;
static SEEN: Mutex<Seen> = Mutex::new(Seen { app_turns: VecDeque::new(), app_sessions: VecDeque::new(), persons: VecDeque::new() });

fn keep(list: &mut VecDeque<String>, id: &str) {
    if id.is_empty() || list.iter().any(|x| x == id) {
        return;
    }
    if list.len() >= KEPT {
        list.pop_front();
    }
    list.push_back(id.to_string());
}

// An event as the app's own requests go: None for one read as it is;
// Some(None) for one that changes nothing (a step or the end of the app's
// turn, its turn in a session the person spoke in); Some(Some(kind)) for one
// to be that instead (its turn in a session begun for it: that session's
// end, so that it does not stay in the list with nothing in it).
fn as_app_asks(e: &Value, name: &str) -> Option<Option<Kind>> {
    let (session, turn) = (s(e, "session_id"), s(e, "turn_id"));
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if name == "UserPromptSubmit" {
        if !is_app_generated(s(e, "prompt")) {
            seen.app_sessions.retain(|x| x != session);
            keep(&mut seen.persons, session);
            return None;
        }
        keep(&mut seen.app_turns, turn);
        // A session not heard from since the app reading began is taken
        // for one begun for it.
        if seen.persons.iter().any(|x| x == session) {
            return Some(None);
        }
        keep(&mut seen.app_sessions, session);
        return Some(Some(Kind::SessionEnd));
    }
    let is_apps = (!turn.is_empty() && seen.app_turns.iter().any(|x| x == turn)) || seen.app_sessions.iter().any(|x| x == session);
    is_apps.then_some(None)
}

// The files a patch adds, changes or deletes.
pub fn patched(patch: &str) -> Vec<&str> {
    patch
        .lines()
        .filter_map(|line| ["*** Add File: ", "*** Update File: ", "*** Delete File: "].iter().find_map(|p| line.strip_prefix(p)))
        .map(str::trim)
        .collect()
}

// So much of a rollout's end is read for a command's ending: its line, with
// all the command printed (a few hundred KB at most seen), is written before
// its PostToolUse runs, and only a few lines after it by the time a hook in
// the background reads it.
const ROLLOUT_TAIL: u64 = 1024 * 1024;

// Whether the shell command `id` failed. Its PostToolUse says only what it
// printed, a non-zero exit as a zero one (CLI 0.162); the session's rollout
// (the hook's transcript_path) has its ending by then, as Codex writes it:
// an event_msg item_completed whose item is a CommandExecution of the hook's
// tool_use_id, with its exit_code. Undocumented: not failed when it reads
// otherwise, nor with no rollout (codex exec --ephemeral).
pub fn command_failed(rollout: &str, id: &str) -> bool {
    if id.is_empty() {
        return false;
    }
    let Some(lines) = tail(rollout, ROLLOUT_TAIL) else { return false };
    let quoted = format!("\"{id}\"");
    lines
        .lines()
        .rev()
        .filter(|line| line.contains("\"item_completed\"") && line.contains(&quoted))
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|entry| s(&entry["payload"], "type") == "item_completed" && s(&entry["payload"]["item"], "type") == "CommandExecution" && s(&entry["payload"]["item"], "id") == id)
        .and_then(|entry| entry["payload"]["item"]["exit_code"].as_i64())
        .is_some_and(|code| code != 0)
}

// Whether Codex approves the session's requests itself: the person let it
// (the desktop app's Approve for me; approvals_reviewer = "auto_review",
// "guardian_subagent" before). Codex runs the PermissionRequest hooks first,
// and asks its own reviewer, never the person, once none answered: one held
// for the person to answer only kept them from it (zhoupengjie/Wakuwaku#90).
// The hook does not say (its permission_mode is "default" either way); the
// session's rollout does, in the settings Codex writes as each turn the
// person begins starts, before any of its steps (turn_context): the latest is
// this turn's. Search backwards in bounded blocks, even after a long turn.
// Undocumented, as Codex writes it now (CLI 0.162): not when
// it reads otherwise, nor with no rollout.
pub fn auto_reviewed(rollout: &str) -> bool {
    std::fs::File::open(rollout)
        .and_then(|mut file| scan_reviewer(&mut file))
        .unwrap_or(false)
}

fn scan_reviewer(file: &mut (impl std::io::Read + std::io::Seek)) -> std::io::Result<bool> {
    use std::io::{BufReader, Read, SeekFrom};

    // Deserialize just these fields. In particular, never collect a whole
    // multi-block message, image or tool result in memory.
    #[derive(serde::Deserialize)]
    struct Entry {
        r#type: String,
        payload: Option<Settings>,
    }
    #[derive(serde::Deserialize)]
    struct Settings {
        approvals_reviewer: Option<String>,
    }

    let mut block_end = file.seek(SeekFrom::End(0))?;
    let mut line_end = block_end;
    let mut block = vec![0; ROLLOUT_TAIL as usize];
    let mut candidate = false;
    while block_end > 0 {
        let start = block_end.saturating_sub(ROLLOUT_TAIL);
        let bytes = &mut block[..(block_end - start) as usize];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(bytes)?;
        let mut offset = block_end;
        for part in bytes.rsplit(|&byte| byte == b'\n') {
            offset -= part.len() as u64;
            // If the marker crosses a block boundary, one half still
            // occurs intact. Validate the full record before using it.
            let text = String::from_utf8_lossy(part);
            candidate |= text.contains("\"turn_") || text.contains("context\"");
            if offset == start && start != 0 {
                break;
            }
            if candidate {
                let entry = if line_end <= block_end {
                    serde_json::from_slice::<Entry>(part)
                } else {
                    file.seek(SeekFrom::Start(offset))?;
                    let record = file.by_ref().take(line_end - offset);
                    serde_json::from_reader(BufReader::new(record))
                };
                if let Ok(entry) = entry {
                    if entry.r#type == "turn_context" {
                        let reviewer = entry.payload.and_then(|settings| settings.approvals_reviewer);
                        return Ok(matches!(reviewer.as_deref(), Some("auto_review" | "guardian_subagent")));
                    }
                }
            }
            candidate = false;
            if offset == 0 {
                break;
            }
            offset -= 1;
            line_end = offset;
        }
        block_end = start;
    }
    Ok(false)
}

// A Codex hook event as a session's doing, or None for one that changes nothing.
pub fn to_event(e: &Value) -> Option<AgentEvent> {
    if !e.is_object() {
        return None;
    }
    let (name, tool) = (s(e, "hook_event_name"), s(e, "tool_name"));
    let input = e.get("tool_input").cloned().unwrap_or(Value::Null);
    let call = || Call::new(s(e, "tool_use_id"), tool, input.clone());
    // The desktop app's own requests: no doing of the person's.
    if let Some(instead) = as_app_asks(e, name) {
        return instead.map(|kind| event_of(e, kind));
    }
    let kind = match name {
        "SessionStart" if s(e, "source") == "compact" => return None,
        "SessionStart" => Kind::SessionStart,
        "SessionEnd" => Kind::SessionEnd,
        "UserPromptSubmit" => Kind::TurnStart { prompt: given(person_words(s(e, "prompt"))) },
        // Its question to the person waits on them like a prompt.
        "PreToolUse" if tool == "request_user_input" => Kind::Waiting { wait: Wait::question() },
        "PreToolUse" => Kind::ToolStart { call: call() },
        "PostToolUse" if tool == "Bash" && command_failed(s(e, "transcript_path"), s(e, "tool_use_id")) => Kind::ToolFailed { call: call(), quiet: false },
        // Every file its patch changed, by its whole path.
        "PostToolUse" => {
            let files: Vec<String> = if tool == "apply_patch" { patched(s(&input, "command")).iter().map(|f| absolute(s(e, "cwd"), f)).collect() } else { Vec::new() };
            Kind::ToolDone { call: Call { file: files.first().cloned(), files, ..call() } }
        }
        // Codex's own to approve, not the person's: nothing waits on them.
        "PermissionRequest" if auto_reviewed(s(e, "transcript_path")) => return None,
        "PermissionRequest" => Kind::Waiting { wait: Wait::Approval { what: What::Call { call: call() }, answer_in: AnswerIn::Here } },
        "Stop" => Kind::Done,
        // Stopped by the person.
        "Interrupt" => Kind::Stopped,
        _ => return None,
    };
    Some(event_of(e, kind))
}

fn event_of(e: &Value, kind: Kind) -> AgentEvent {
    AgentEvent {
        agent: Agent::Codex,
        session: s(e, "session_id").to_string(),
        within: false,
        cwd: given(s(e, "cwd")),
        turn: given(s(e, "turn_id")),
        title: None,
        reply: given(s(e, "last_assistant_message")),
        kind,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::{SessionRegistry, Status};
    use serde_json::json;

    #[test]
    fn review_across_blocks_uses_the_latest_context() {
        let auto = r#"{"type":"turn_context","payload":{"approvals_reviewer":"auto_review"}}"#;
        let user = r#"{"type":"turn_context","payload":{"approvals_reviewer":"user"}}"#;
        let scan = |data: String| scan_reviewer(&mut std::io::Cursor::new(data)).unwrap();
        let block = ROLLOUT_TAIL as usize;
        for boundary in [0, 1, 12, 16, auto.len() - 1, auto.len(), auto.len() + 1] {
            let padding = "x".repeat(block + boundary - auto.len() - 1);
            assert!(scan(format!("{user}\n{auto}\n{padding}")));
        }
        let large = "界".repeat(block);
        assert!(scan(format!("{auto}\r\n{large}\n{{\"type\":\"turn_context\"")));
        assert!(!scan(format!("{auto}\n{user}\n{large}")));
        assert!(scan(format!(r#"{{"type":"turn_context","payload":{{"other":"{large}","approvals_reviewer":"auto_review"}}}}"#)));
    }

    #[test]
    fn the_files_a_patch_touches() {
        let patch = "*** Begin Patch\n*** Add File: hello.txt\n+hi\n*** Update File: D:\\w\\b.txt\n@@\n-a\n+b\n*** Delete File: old.txt\n*** End Patch";
        assert_eq!(patched(patch), ["hello.txt", "D:\\w\\b.txt", "old.txt"]);
        assert!(patched("not a patch").is_empty());
        // A patch done: every file it changed, whole (zhoupengjie/agent-hub#2).
        let done = json!({ "hook_event_name": "PostToolUse", "session_id": "s", "cwd": "D:\\w", "tool_name": "apply_patch", "tool_input": { "command": patch } });
        let Some(AgentEvent { kind: Kind::ToolDone { call }, .. }) = to_event(&done) else { panic!("no tool done") };
        assert_eq!((call.file.as_deref(), call.files.as_slice()), (Some("D:\\w\\hello.txt"), &["D:\\w\\hello.txt".to_string(), "D:\\w\\b.txt".into(), "D:\\w\\old.txt".into()][..]));
    }

    // A command that exits non-zero: failed, by the rollout's record of it
    // (CLI 0.162.1, as measured); one that exits 0, one not in it, one with
    // no rollout: done as before.
    #[test]
    fn a_command_failed_by_its_exit_code() {
        let dir = std::env::temp_dir().join(format!("agent-core-codex-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rollout = dir.join("rollout.jsonl");
        let ended = |id: &str, code: i64, status: &str| {
            json!({ "timestamp": "2026-10-25T17:33:20.000Z", "type": "event_msg", "payload": { "type": "item_completed", "thread_id": "th", "turn_id": "t1", "item": { "type": "CommandExecution", "id": id, "command": ["pwsh.exe", "-Command", "x"], "status": status, "aggregated_output": format!("\"{id}\" printed"), "exit_code": code } } }).to_string()
        };
        let lines = [
            // The first line read, cut.
            r#"utput":"…","exit_code":1}}}"#.to_string(),
            ended("exec-1", 1, "failed"),
            ended("exec-2", 0, "completed"),
            json!({ "type": "response_item", "payload": { "type": "message", "role": "assistant", "content": "exec-3 next" } }).to_string(),
        ];
        std::fs::write(&rollout, lines.join("\n")).unwrap();
        let path = rollout.to_string_lossy().to_string();
        assert_eq!((command_failed(&path, "exec-1"), command_failed(&path, "exec-2"), command_failed(&path, "exec-3"), command_failed(&path, "")), (true, false, false, false));
        assert!(!command_failed("Z:\\no\\such\\rollout.jsonl", "exec-1"));
        let done = |id: &str, tool: &str, rollout: &str| to_event(&hook("PostToolUse", "fail", "t1", json!({ "tool_name": tool, "tool_use_id": id, "tool_input": { "command": "Get-Item nope" }, "tool_response": "Get-Item: not found", "transcript_path": rollout }))).unwrap().kind;
        assert!(matches!(done("exec-1", "Bash", &path), Kind::ToolFailed { call, quiet: false } if call.id.as_deref() == Some("exec-1")));
        assert!(matches!(done("exec-2", "Bash", &path), Kind::ToolDone { .. }));
        // Only a shell command's; none with no rollout (--ephemeral).
        assert!(matches!(done("exec-1", "apply_patch", &path), Kind::ToolDone { .. }));
        assert!(matches!(done("exec-1", "Bash", ""), Kind::ToolDone { .. }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Approve for me (approvals_reviewer auto_review, as the turn's settings
    // in the rollout say): a request to approve is Codex's, nothing waits on
    // the person; the person's to answer (user) waits as ever, as with no
    // rollout. The latest turn's settings count (zhoupengjie/Wakuwaku#90).
    #[test]
    fn a_request_codex_approves_itself() {
        let dir = std::env::temp_dir().join(format!("agent-core-codex-review-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let turn = |id: &str, reviewer: Option<&str>| {
            let mut payload = json!({ "turn_id": id, "cwd": "D:\\w", "approval_policy": "on-request", "sandbox_policy": { "type": "workspace-write" }, "model": "gpt-5.6" });
            if let Some(r) = reviewer {
                payload["approvals_reviewer"] = json!(r);
            }
            json!({ "timestamp": "2026-10-25T10:00:00.000Z", "type": "turn_context", "payload": payload }).to_string()
        };
        let said = json!({ "type": "response_item", "payload": { "type": "message", "role": "user", "content": "say \"turn_context\" once" } }).to_string();
        let write = |name: &str, lines: &[String]| {
            let path = dir.join(name);
            std::fs::write(&path, lines.join("\n")).unwrap();
            path.to_string_lossy().to_string()
        };
        let auto = write("auto.jsonl", &[turn("t1", Some("user")), said.clone(), turn("t2", Some("auto_review")), said.clone()]);
        let back = write("back.jsonl", &[turn("t1", Some("auto_review")), turn("t2", Some("user"))]);
        let older = write("older.jsonl", &[turn("t1", Some("guardian_subagent"))]);
        let none = write("none.jsonl", &[turn("t1", None)]);
        assert_eq!((auto_reviewed(&auto), auto_reviewed(&back), auto_reviewed(&older), auto_reviewed(&none), auto_reviewed("")), (true, false, true, false, false));
        let ask = |rollout: &str| to_event(&hook("PermissionRequest", "review-90", "t2", json!({ "tool_name": "Bash", "tool_use_id": "exec-9", "tool_input": { "command": "npm install" }, "transcript_path": rollout })));
        assert!(ask(&auto).is_none());
        assert!(matches!(ask(&back).unwrap().kind, Kind::Waiting { wait: Wait::Approval { .. } }));
        assert!(matches!(ask("").unwrap().kind, Kind::Waiting { wait: Wait::Approval { .. } }));
        // Its settings further back than the end read: found all the same.
        let long = write("long.jsonl", &[turn("t1", Some("auto_review")), "x".repeat(ROLLOUT_TAIL as usize + 10)]);
        assert!(auto_reviewed(&long));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // The person's words, as the desktop app hands them on with what they
    // attached (Codex Desktop 26.1013; zhoupengjie/Wakuwaku#74).
    #[test]
    fn the_person_words_in_a_prompt() {
        assert_eq!(person_words("fix the login page"), "fix the login page");
        let image = "# Files mentioned by the user:\n\n## shot.png: C:\\w\\shot.png\nImage attachment: true\n\n## My request for Codex:\nwhy is this button grey?\n";
        assert_eq!(person_words(image), "why is this button grey?");
        let comment = "<page-comment-context>\nthe header\n</page-comment-context>\n## My request:\nmake it blue";
        assert_eq!(person_words(comment), "make it blue");
        // Only an image, no words: no prompt, the name it had stays.
        let only = "# Files mentioned by the user:\n\n## a.png: C:\\w\\a.png\nImage attachment: true\n\n## My request for Codex:\n";
        assert_eq!(to_event(&hook("UserPromptSubmit", "words-74", "w1", json!({ "prompt": only }))).unwrap().kind, Kind::TurnStart { prompt: None });
        assert_eq!(to_event(&hook("UserPromptSubmit", "words-74", "w2", json!({ "prompt": image }))).unwrap().kind, Kind::TurnStart { prompt: Some("why is this button grey?".into()) });
    }

    fn hook(name: &str, session: &str, turn: &str, more: Value) -> Value {
        let mut e = json!({ "hook_event_name": name, "session_id": session, "turn_id": turn, "cwd": "D:\\w\\pet" });
        for (k, v) in more.as_object().unwrap() {
            e[k] = v.clone();
        }
        e
    }

    const SUGGEST: &str = "This is an app-generated request for a suggested next user message. Reply with one short message.";

    // An event read and kept in the registry: what it was read as.
    fn feed(r: &mut SessionRegistry, e: Value) -> Option<Kind> {
        let ev = to_event(&e)?;
        r.apply(&ev, 1);
        Some(ev.kind)
    }

    // The desktop app's own request for a suggested next message, in a
    // session begun for it: the session gone, its steps and ending nothing;
    // it counts once the person speaks in it (zhoupengjie/Wakuwaku#74).
    #[test]
    fn the_app_asking_in_a_session_of_its_own() {
        let r = &mut SessionRegistry::default();
        assert_eq!(feed(r, hook("SessionStart", "app-74", "", json!({ "source": "startup" }))), Some(Kind::SessionStart));
        assert_eq!(feed(r, hook("UserPromptSubmit", "app-74", "a1", json!({ "prompt": SUGGEST }))), Some(Kind::SessionEnd));
        assert_eq!(feed(r, hook("PreToolUse", "app-74", "a1", json!({ "tool_name": "Bash" }))), None);
        assert_eq!(feed(r, hook("Stop", "app-74", "a1", json!({ "last_assistant_message": "Looks good, thanks!" }))), None);
        assert_eq!(feed(r, hook("SessionEnd", "app-74", "", json!({}))), None);
        assert_eq!(r.sessions().count(), 0);
        feed(r, hook("UserPromptSubmit", "app-74", "p1", json!({ "prompt": "now add a test" }))).unwrap();
        feed(r, hook("Stop", "app-74", "p1", json!({ "last_assistant_message": "Added." }))).unwrap();
        let s = r.get("app-74").unwrap();
        assert_eq!((s.prompt.as_deref(), s.reply.as_deref()), (Some("now add a test"), Some("Added.")));
    }

    // In a session the person spoke in: that turn alone left out, the
    // session as it was.
    #[test]
    fn the_app_asking_in_the_person_session() {
        let r = &mut SessionRegistry::default();
        feed(r, hook("UserPromptSubmit", "mine-74", "m1", json!({ "prompt": "fix the login page" }))).unwrap();
        feed(r, hook("Stop", "mine-74", "m1", json!({ "last_assistant_message": "Fixed." }))).unwrap();
        assert_eq!(feed(r, hook("UserPromptSubmit", "mine-74", "m2", json!({ "prompt": SUGGEST }))), None);
        assert_eq!(feed(r, hook("Stop", "mine-74", "m2", json!({ "last_assistant_message": "Thanks!" }))), None);
        let s = r.get("mine-74").unwrap();
        assert_eq!((&s.status, s.prompt.as_deref(), s.reply.as_deref()), (&Status::Done { edited: false }, Some("fix the login page"), Some("Fixed.")));
        // The person's next words, whatever they are, its name now.
        feed(r, hook("UserPromptSubmit", "mine-74", "m3", json!({ "prompt": "thanks, all good" }))).unwrap();
        assert_eq!(r.get("mine-74").unwrap().prompt.as_deref(), Some("thanks, all good"));
    }
}
