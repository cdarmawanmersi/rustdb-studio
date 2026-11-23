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
}
