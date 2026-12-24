//! End-to-end, against a fake Ollama: what a run's exit code says about a
//! loop that does not pass, and the warning of `--resume` about finished
//! agents whose prompt changed.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

const SETTINGS: &str = r#"{
  "memory": {
    "embedder": { "model": "null" },
    "reranker": { "enabled": false },
    "extractor": { "enabled": false }
  },
  "mcp": { "gavieroServer": { "http": { "enabled": false } } }
}"#;

const PROFILE: &str = "client local { model \"ollama:qwen\" privacy public }\ntier local local\n";

/// Answers every chat with a turn that writes the file the prompt names after
/// `FILE:`. A prompt containing `refuse` gets an HTTP 500 the first
/// `refusals` times. Returns the base URL and the prompts seen.
fn fake_ollama(refuse: &'static str, refusals: usize) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake ollama");
    let addr = listener.local_addr().unwrap();
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let seen = prompts.clone();
    std::thread::spawn(move || {
        let mut refused = 0;
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            let _ = reader.read_line(&mut request_line);
            let mut content_length = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim_end().is_empty() {
                    break;
                }
                if let Some((name, value)) = line.trim_end().split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    content_length = value.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; content_length];
            let _ = reader.read_exact(&mut body);
            let body = String::from_utf8_lossy(&body).into_owned();
            let is_chat = request_line.starts_with("POST") && request_line.contains("/api/chat");
            if is_chat {
                seen.lock().unwrap().push(body.clone());
            }
            if is_chat && !refuse.is_empty() && body.contains(refuse) && refused < refusals {
                refused += 1;
                let _ = write!(
                    stream,
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nboom"
                );
                continue;
            }
            let file: String = body
                .split("FILE:")
                .nth(1)
                .unwrap_or("out/none.md")
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || "/.-_".contains(*c))
                .collect();
            let chunk = serde_json::json!({
                "model": "qwen",
                "message": {
                    "role": "assistant",
                    "content": format!("<file path=\"{file}\">\nbody\n</file>")
                },
                "done": false
            });
            let done = serde_json::json!({
                "model": "qwen", "done": true, "total_duration": 1_000_000,
                "eval_count": 2, "prompt_eval_count": 5
            });
            let payload = format!("{chunk}\n{done}\n");
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
        }
    });
    (format!("http://{addr}"), prompts)
}

fn workspace(script: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".gaviero")).unwrap();
    std::fs::write(dir.path().join(".gaviero").join("settings.json"), SETTINGS).unwrap();
    std::fs::write(dir.path().join("wf.gaviero"), script).unwrap();
    std::fs::write(dir.path().join("local-profile.gaviero"), PROFILE).unwrap();
    dir
}

fn run(dir: &Path, ollama: &str, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_gaviero-cli"))
        .arg("--script")
        .arg(dir.join("wf.gaviero"))
        .arg("--profile")
        .arg(dir.join("local-profile.gaviero"))
        .arg("--workspace")
        .arg(dir)
        .arg("--ollama-base-url")
        .arg(ollama)
        .args(["--model", "ollama:qwen", "--no-mcp"])
        .args(["--skip-mcp-preflight", "--run-timeout", "120"])
        .args(extra)
        .env("GAVIERO_EMBEDDER_MODEL", "null")
        .env("GAVIERO_CLI_RUNS_DIR", dir.join("cli-runs"))
        .env("GAVIERO_CLAIMS_DIR", dir.join("claims"))
        .output()
        .expect("spawn gaviero-cli")
}

fn two_steps(first_prompt: &str) -> String {
    format!(
        r#"
agent first {{
    description "first step"
    tier local
    scope {{ owned ["out/first.md"] }}
    prompt "{first_prompt} FILE:out/first.md"
    max_retries 0
}}
agent second {{
    description "second step"
    tier local
    depends_on [first]
    scope {{ owned ["out/second.md"] }}
    prompt "SECOND FILE:out/second.md"
    max_retries 0
}}
workflow run {{
    execution_mode document
    steps [first second]
    max_parallel 1
}}
"#
    )
}

#[test]
fn resume_warns_about_a_finished_agent_whose_prompt_changed() {
    let dir = workspace(&two_steps("ORIGINAL"));
    let (ollama, prompts) = fake_ollama("SECOND", 1);
    assert!(!run(dir.path(), &ollama, &[]).status.success(), "the second step fails");
    assert!(dir.path().join("out/first.md").is_file());

    std::fs::write(dir.path().join("wf.gaviero"), two_steps("REWORDED")).unwrap();
    let output = run(dir.path(), &ollama, &["--resume"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("[resume] WARNING: the prompt or model of 1 finished agent(s)"), "{stderr}");
    assert!(stderr.contains("checkpoint: first"), "{stderr}");
    assert!(dir.path().join("out/second.md").is_file(), "the run went on");
    assert!(
        !prompts.lock().unwrap().iter().any(|p| p.contains("REWORDED")),
        "the finished agent did not run again"
    );
}

#[test]
fn resume_without_an_edit_does_not_warn() {
    let dir = workspace(&two_steps("ORIGINAL"));
    let (ollama, _) = fake_ollama("SECOND", 1);
    assert!(!run(dir.path(), &ollama, &[]).status.success());
    let output = run(dir.path(), &ollama, &["--resume"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("[resume] loaded checkpoint: 1/2"), "{stderr}");
    assert!(!stderr.contains("WARNING: the prompt or model"), "{stderr}");
}

#[test]
fn a_loop_agent_that_runs_again_is_warned_about_only_once() {
    let (ollama, prompts) = fake_ollama("", 0);
    let dir = workspace(&loop_script(""));
    assert!(!run(dir.path(), &ollama, &[]).status.success());

    let reworded = loop_script("").replace("FILE:out", "REWORDED FILE:out");
    std::fs::write(dir.path().join("wf.gaviero"), reworded).unwrap();
    let output = run(dir.path(), &ollama, &["--resume"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("checkpoint: writer"), "{stderr}");
    assert!(stderr.contains("agents of a loop that has not passed yet do run again"), "{stderr}");
    assert!(prompts.lock().unwrap().iter().any(|p| p.contains("REWORDED")));

    // Its latest result came from the reworded prompt.
    let output = run(dir.path(), &ollama, &["--resume"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("[resume] loaded checkpoint"), "{stderr}");
    assert!(!stderr.contains("WARNING: the prompt or model"), "{stderr}");
}

fn loop_script(setting: &str) -> String {
    format!(
        r#"
agent writer {{
    description "write the report"
    tier local
    scope {{ owned ["out/report.md"] }}
    prompt "FILE:out/report.md"
    max_retries 0
}}
workflow run {{
    execution_mode document
    steps [ loop {{ agents [writer] max_iterations 2 until command "exit 1" {setting} }} ]
    max_parallel 1
}}
"#
    )
}

#[test]
fn a_loop_that_does_not_pass_exits_with_an_error_unless_accepted() {
    let (ollama, _) = fake_ollama("", 0);
    let dir = workspace(&loop_script(""));
    let output = run(dir.path(), &ollama, &[]);
    let (stdout, stderr) = (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    );
    assert!(!output.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.contains("INCOMPLETE: the loop of writer did not pass"), "{stdout}");
    assert!(dir.path().join("out/report.md").is_file(), "files stay");

    let accepted = workspace(&loop_script("on_exhausted accept"));
    let output = run(accepted.path(), &ollama, &[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("INCOMPLETE"));
}
