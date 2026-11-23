//! Chat with the person's local Claude Code (`claude -p`), run in the background.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct Reply {
    pub text: String,
    pub session_id: Option<String>,
    pub cost_usd: Option<f64>,
}

/// A question on its way. Poll `rx`; set `cancel` to stop it.
pub struct Pending {
    pub rx: Receiver<Result<Reply, String>>,
    pub cancel: Arc<AtomicBool>,
    pub started: Instant,
}

/// Ask Claude Code. `session` continues an earlier conversation.
/// No tools, no MCP servers, no project files: it can only read what we send and answer.
pub fn ask(prompt: String, system: String, session: Option<String>, ctx: eframe::egui::Context) -> Pending {
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let stop = cancel.clone();
    std::thread::spawn(move || {
        let r = run(&prompt, &system, session.as_deref(), &stop);
        let _ = tx.send(r);
        ctx.request_repaint();
    });
    Pending { rx, cancel, started: Instant::now() }
}

fn run(prompt: &str, system: &str, session: Option<&str>, stop: &AtomicBool) -> Result<Reply, String> {
    // An empty folder as working directory, so nothing from any project is in reach.
    let dir = std::env::temp_dir().join("rustdb-studio-ai");
    let _ = std::fs::create_dir_all(&dir);
    let mut cmd = Command::new("claude");
    cmd.args(["-p", "--output-format", "json", "--tools", "", "--strict-mcp-config", "--safe-mode"])
        .args(["--system-prompt", system])
        .current_dir(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(s) = session {
        cmd.args(["--resume", s]);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: no console flashing up
    }
    let mut child = cmd.spawn().map_err(|e| {
        format!("Could not start Claude Code (`claude`): {e}. Install it and log in once from a terminal.")
    })?;
    // The prompt goes in on stdin: no command-line length limit, no quoting trouble.
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(prompt.as_bytes()).map_err(|e| e.to_string())?;
    }
    // Read output on helper threads so a full pipe can't stall the process.
    let mut out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    let out_t = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let err_t = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });
    loop {
        if stop.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Cancelled.".into());
        }
        if child.try_wait().map_err(|e| e.to_string())?.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let stdout = out_t.join().unwrap_or_default();
    let stderr = err_t.join().unwrap_or_default();
    parse(&stdout).ok_or_else(|| {
        let msg = if stderr.trim().is_empty() { stdout.trim() } else { stderr.trim() };
        format!("Claude Code didn't answer: {}", msg.chars().take(600).collect::<String>())
    })?
}

/// Read the `--output-format json` result.
fn parse(stdout: &str) -> Option<Result<Reply, String>> {
    let v: serde_json::Value = serde_json::from_str(stdout.trim()).ok()?;
    let text = v.get("result").and_then(|r| r.as_str()).unwrap_or_default().to_string();
    if v.get("is_error").and_then(|e| e.as_bool()).unwrap_or(false) {
        return Some(Err(if text.is_empty() { "Claude Code reported an error.".into() } else { text }));
    }
    Some(Ok(Reply {
        text,
        session_id: v.get("session_id").and_then(|s| s.as_str()).map(str::to_string),
        cost_usd: v.get("total_cost_usd").and_then(|c| c.as_f64()),
    }))
}

// ---------------------------------------------------------------- saved conversations

#[derive(Clone, Copy, PartialEq, Debug, serde::Serialize, serde::Deserialize)]
pub enum Role {
    User,
    Assistant,
    Error,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ChatMsg {
    pub role: Role,
    pub text: String,
    /// Small grey line: what was sent along, or time and cost.
    pub meta: String,
}

/// A saved chat, so it can be found and continued later.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Conversation {
    pub id: u64,
    pub title: String,
    pub msgs: Vec<ChatMsg>,
    /// Claude Code session to continue it with.
    pub session: Option<String>,
    /// Connection whose table structure Claude already has in that session.
    pub schema_for: Option<u64>,
    /// Name of the connection it was about (for the list).
    pub conn_name: String,
    /// Last change, seconds since 1970.
    pub updated: u64,
}

/// Keep at most this many saved chats.
pub const MAX_CHATS: usize = 100;

pub fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// The chat's title: its first question, shortened.
pub fn title_of(msgs: &[ChatMsg]) -> String {
    let q = msgs.iter().find(|m| m.role == Role::User).map_or("New chat", |m| m.text.as_str());
    let one: String = q.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() > 60 { one.chars().take(57).collect::<String>() + "…" } else { one }
}

/// Insert or update a chat in the list, newest first, capped at MAX_CHATS.
pub fn upsert(history: &mut Vec<Conversation>, c: Conversation) {
    history.retain(|h| h.id != c.id);
    history.insert(0, c);
    history.sort_by(|a, b| b.updated.cmp(&a.updated));
    history.truncate(MAX_CHATS);
}

/// "just now", "5 min ago", "3 h ago", "yesterday", "4 days ago", else the date (YYYY-MM-DD).
pub fn ago(now: u64, then: u64) -> String {
    let s = now.saturating_sub(then);
    match s {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", s / 60),
        3600..=86_399 => format!("{} h ago", s / 3600),
        86_400..=172_799 => "yesterday".into(),
        172_800..=604_799 => format!("{} days ago", s / 86_400),
        _ => {
            // Days since 1970 to a calendar date (proleptic Gregorian).
            let z = (then / 86_400) as i64 + 719_468;
            let era = z.div_euclid(146_097);
            let doe = z - era * 146_097;
            let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
            let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
            let mp = (5 * doy + 2) / 153;
            let d = doy - (153 * mp + 2) / 5 + 1;
            let m = if mp < 10 { mp + 3 } else { mp - 9 };
            let y = yoe + era * 400 + i64::from(m <= 2);
            format!("{y:04}-{m:02}-{d:02}")
        }
    }
}

/// The earlier messages as text, for when Claude's own session is gone (last `n`, each shortened).
pub fn transcript(msgs: &[ChatMsg], n: usize) -> String {
    let start = msgs.len().saturating_sub(n);
    msgs[start..]
        .iter()
        .filter(|m| m.role != Role::Error)
        .map(|m| {
            let who = if m.role == Role::User { "User" } else { "Assistant" };
            let text: String = m.text.chars().take(1500).collect();
            format!("{who}: {text}")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Split an answer into plain text and ```code``` blocks: (is_code, language, text).
pub fn segments(text: &str) -> Vec<(bool, String, String)> {
    let mut out = vec![];
    let mut rest = text;
    while let Some(i) = rest.find("```") {
        if !rest[..i].trim().is_empty() {
            out.push((false, String::new(), rest[..i].trim().to_string()));
        }
        let after = &rest[i + 3..];
        let (lang, body) = after.split_once('\n').unwrap_or(("", after));
        let end = body.find("```").unwrap_or(body.len());
        out.push((true, lang.trim().to_lowercase(), body[..end].trim_end().to_string()));
        rest = body.get(end + 3..).unwrap_or("");
    }
    if !rest.trim().is_empty() {
        out.push((false, String::new(), rest.trim().to_string()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_reply_and_code_blocks() {
        let r = parse(r#"{"type":"result","is_error":false,"result":"Hi","session_id":"abc","total_cost_usd":0.01}"#);
        let r = r.unwrap().unwrap();
        assert_eq!((r.text.as_str(), r.session_id.as_deref()), ("Hi", Some("abc")));
        assert!(parse("not json").is_none());
        let s = segments("Try this:\n```sql\nSELECT 1;\n```\nDone.");
        assert_eq!(s.len(), 3);
        assert_eq!((s[1].0, s[1].1.as_str(), s[1].2.as_str()), (true, "sql", "SELECT 1;"));
    }

    #[test]
    fn saves_and_lists_chats() {
        let m = |role, t: &str| ChatMsg { role, text: t.into(), meta: String::new() };
        let msgs = vec![m(Role::User, "  Which   city has most revenue? "), m(Role::Assistant, "Dublin"), m(Role::Error, "x")];
        assert_eq!(title_of(&msgs), "Which city has most revenue?");
        assert_eq!(title_of(&[]), "New chat");
        assert_eq!(transcript(&msgs, 10), "User:   Which   city has most revenue? \n\nAssistant: Dublin");

        let conv = |id, updated| Conversation { id, title: String::new(), msgs: vec![], session: None, schema_for: None, conn_name: String::new(), updated };
        let mut h = vec![];
        upsert(&mut h, conv(1, 10));
        upsert(&mut h, conv(2, 20));
        upsert(&mut h, conv(1, 30)); // updating moves it to the top, no duplicate
        assert_eq!(h.iter().map(|c| c.id).collect::<Vec<_>>(), [1, 2]);

        assert_eq!(ago(1000, 1000), "just now");
        assert_eq!(ago(10_000, 10_000 - 7200), "2 h ago");
        assert_eq!(ago(2_000_000_000, 1_700_000_000), "2023-11-14");
    }
}
