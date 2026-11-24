//! End-to-end tests of `kumikit.threads` against a real `kumikit serve` and
//! `fake-acp-agent` through `provider-acp` and the `kumikit mcp` tool gateway (ADR 0030):
//! - `suggest_title`, `list_threads`, `read_thread`, `list_queue`.
//! - `wake_me` with `afterCommand` is denied when the plugin has no `spawn` permission.
//! - `wake_me` with `afterThread` wakes the calling thread once the other thread ends.
//! - `message_thread` (`effect = "write"`) waits for an approval before sending.
//! - User rename locks `titleSource = user` so later `suggest_title` calls do not overwrite it.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

const DEADLINE: Duration = Duration::from_secs(60);

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

fn exe(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    }
}

struct Bins {
    kumikit: PathBuf,
    fake_agent: PathBuf,
    acp_dir: PathBuf,
    acp_wasm: PathBuf,
    threads_wasm: PathBuf,
}

impl Bins {
    fn locate() -> Self {
        let k = std::env::var_os("KUMIKIT_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| repo_root().parent().unwrap().join("kumikit"));
        let b = Bins {
            kumikit: k.join("target/debug").join(exe("kumikit")),
            fake_agent: k
                .join("target/kumikit-test/release")
                .join(exe("fake-acp-agent")),
            acp_dir: k.join("plugins/provider-acp"),
            acp_wasm: k.join("target/kumikit-test/wasm32-wasip2/release/kumikit_provider_acp.wasm"),
            threads_wasm: repo_root().join("target/wasm32-wasip2/release/kumikit_threads.wasm"),
        };
        for f in [&b.kumikit, &b.fake_agent, &b.acp_wasm, &b.threads_wasm] {
            assert!(f.is_file(), "{} is missing", f.display());
        }
        b
    }

    fn pack(&self, dir: &Path, out: &Path) {
        let o = Command::new(&self.kumikit)
            .args(["plugin", "pack"])
            .arg(dir)
            .arg("-o")
            .arg(out)
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "kumikit plugin pack {}: {}",
            dir.display(),
            String::from_utf8_lossy(&o.stderr)
        );
    }
}

struct Core {
    tmp: TempDir,
    workspace: PathBuf,
    core: Child,
    bridge: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<Value>,
    next_id: u64,
    events: Vec<Value>,
}

impl Core {
    fn start(bins: &Bins) -> Self {
        let tmp = tempfile::Builder::new().prefix("kkt").tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let socket = if cfg!(windows) {
            format!(
                r"\\.\pipe\kkt-{}",
                tmp.path().file_name().unwrap().to_string_lossy()
            )
        } else {
            tmp.path().join("s.sock").to_string_lossy().into_owned()
        };
        let workspace = tmp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();

        let mut paths = vec![bins.fake_agent.parent().unwrap().to_path_buf()];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let mut core = Command::new(&bins.kumikit)
            .args(["serve", "--socket", &socket, "--data-dir"])
            .arg(tmp.path().join("data"))
            .env("PATH", std::env::join_paths(paths).unwrap())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdout = core.stdout.take().unwrap();
        let (ready_tx, ready_rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if line.starts_with("ready") {
                    let _ = ready_tx.send(());
                }
            }
        });
        ready_rx.recv_timeout(DEADLINE).expect("no ready line");

        let mut bridge = Command::new(&bins.kumikit)
            .args(["bridge", "--socket", &socket])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdin = bridge.stdin.take().unwrap();
        let out = bridge.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str::<Value>(&line)
                    && tx.send(v).is_err()
                {
                    break;
                }
            }
        });
        let mut c = Core {
            tmp,
            workspace,
            core,
            bridge,
            stdin,
            rx,
            next_id: 0,
            events: Vec::new(),
        };
        c.call(
            "core.hello",
            json!({ "protocol": "0.9", "client": { "name": "kumikit-threads-e2e", "version": "0" } }),
        );
        c
    }

    fn recv(&mut self, deadline: Instant) -> Value {
        let left = deadline
            .checked_duration_since(Instant::now())
            .expect("deadline passed");
        self.rx.recv_timeout(left).expect("bridge closed")
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(self.stdin, "{req}").unwrap();
        self.stdin.flush().unwrap();
        let deadline = Instant::now() + DEADLINE;
        loop {
            let m = self.recv(deadline);
            if m["method"] == "events.event" {
                self.events.push(m["params"].clone());
            } else if m["id"] == json!(id) {
                assert!(m.get("error").is_none(), "{method}: {}", m["error"]);
                return m["result"].clone();
            }
        }
    }

    fn event(&mut self, topic: &str, deadline: Instant) -> Value {
        if let Some(i) = self.events.iter().position(|e| e["topic"] == topic) {
            return self.events.remove(i);
        }
        loop {
            let m = self.recv(deadline);
            if m["method"] == "events.event" {
                if m["params"]["topic"] == topic {
                    return m["params"].clone();
                }
                self.events.push(m["params"].clone());
            }
        }
    }

    fn install_dir(&mut self, bins: &Bins, name: &str, dir: &Path) -> Value {
        let kkp = self.tmp.path().join(format!("{name}.kkp"));
        bins.pack(dir, &kkp);
        let p = self.call("plugin.install", json!({ "path": kkp }))["plugin"].clone();
        self.call(
            "plugin.enable",
            json!({ "plugin": p["id"], "grant": p["requested"] }),
        )["plugin"]
            .clone()
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        let _ = self.bridge.kill();
        let _ = self.bridge.wait();
        let _ = self.core.kill();
        let _ = self.core.wait();
    }
}

fn install_acp_and_threads(core: &mut Core, bins: &Bins, extra_spawn: Option<&str>) {
    let acp_stage = core.tmp.path().join("stage-acp");
    std::fs::create_dir_all(&acp_stage).unwrap();
    std::fs::copy(
        bins.acp_dir.join("plugin.toml"),
        acp_stage.join("plugin.toml"),
    )
    .unwrap();
    std::fs::copy(
        bins.acp_dir.join("acp.schema.json"),
        acp_stage.join("acp.schema.json"),
    )
    .unwrap();
    std::fs::copy(&bins.acp_wasm, acp_stage.join("plugin.wasm")).unwrap();
    core.install_dir(bins, "provider-acp", &acp_stage);

    let src = repo_root().join("threads");
    let stage = core.tmp.path().join("stage-threads");
    std::fs::create_dir_all(stage.join("tools")).unwrap();
    let mut manifest = std::fs::read_to_string(src.join("plugin.toml")).unwrap();
    if let Some(prog) = extra_spawn {
        manifest = manifest.replace(
            "workspaces = \"linked\"",
            &format!("workspaces = \"linked\"\nspawn = [\"{prog}\"]"),
        );
    }
    std::fs::write(stage.join("plugin.toml"), manifest).unwrap();
    std::fs::copy(src.join("README.md"), stage.join("README.md")).unwrap();
    std::fs::copy(&bins.threads_wasm, stage.join("plugin.wasm")).unwrap();
    for entry in std::fs::read_dir(src.join("tools")).unwrap() {
        let p = entry.unwrap().path();
        std::fs::copy(&p, stage.join("tools").join(p.file_name().unwrap())).unwrap();
    }
    let plugin = core.install_dir(bins, "kumikit-threads", &stage);
    assert_eq!(plugin["id"], "kumikit.threads");
}

fn install_fake_agent(core: &mut Core, bins: &Bins, plugin_id: &str, transcript: &[Value]) {
    let path = core.tmp.path().join(format!("{plugin_id}.jsonl"));
    let body = transcript
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&path, format!("{body}\n")).unwrap();
    let stage = core.tmp.path().join(format!("stage-{plugin_id}"));
    std::fs::create_dir_all(&stage).unwrap();
    let tpath = std::fs::canonicalize(&path)
        .unwrap()
        .to_string_lossy()
        .replace('\\', "\\\\");
    std::fs::write(
        stage.join("plugin.toml"),
        format!(
            "id = \"{plugin_id}\"\nname = \"Agent\"\nversion = \"0.1.0\"\nkind = [\"provider\"]\napi = \"^0.2\"\n\
             [permissions]\nspawn = [\"fake-acp-agent\"]\ntools = true\n\
             [contributes]\nproviders = [{{ id = \"agent\", name = \"Agent\", acp = {{ command = \"fake-acp-agent\", args = [\"replay\", \"{tpath}\"] }} }}]\n"
        ),
    )
    .unwrap();
    core.install_dir(bins, plugin_id, &stage);
}

#[test]
fn agent_uses_wake_me_message_thread_suggest_title_and_spawn_is_denied() {
    let bins = Bins::locate();
    let mut core = Core::start(&bins);
    install_acp_and_threads(&mut core, &bins, None);

    let ws = core.call(
        "workspace.open",
        json!({ "path": core.workspace.to_string_lossy() }),
    )["workspace"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Helper agent for the peer thread (simple echo-like turn).
    install_fake_agent(
        &mut core,
        &bins,
        "test.peer-agent",
        &[
            json!({"from":"client","message":{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}}),
            json!({"from":"agent","message":{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}}),
            json!({"from":"client","message":{"jsonrpc":"2.0","id":2,"method":"session/new","params":{}}}),
            json!({"from":"agent","message":{"jsonrpc":"2.0","id":2,"result":{"sessionId":"p1"}}}),
            json!({"from":"client","message":{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{}}}),
            json!({"from":"agent","message":{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"p1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"peer finished work"}}}}}),
            json!({"from":"agent","message":{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}}),
        ],
    );

    let t_peer = core.call(
        "thread.create",
        json!({ "workspace": ws, "provider": "test.peer-agent/agent" }),
    )["thread"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Main agent runs two turns:
    // Turn 1: calls suggest_title, list_threads, wake_me(afterCommand -> denied without spawn!),
    //         wake_me(afterThread: t_peer), and message_thread(t_peer -> waits for approval!).
    // Turn 2: woken automatically after t_peer finishes!
    install_fake_agent(
        &mut core,
        &bins,
        "test.main-agent",
        &[
            json!({"from":"client","message":{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}}),
            json!({"from":"agent","message":{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}}),
            json!({"from":"client","message":{"jsonrpc":"2.0","id":2,"method":"session/new","params":{}}}),
            json!({"from":"agent","message":{"jsonrpc":"2.0","id":2,"result":{"sessionId":"m1"}}}),
            json!({"from":"client","message":{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{}}}),
            json!({"from":"mcp","session":"m1","call":{"name":"kumikit_threads__suggest_title","arguments":{"title":"Coordinate with peer"}}}),
            json!({"from":"mcp","session":"m1","call":{"name":"kumikit_threads__list_threads","arguments":{}}}),
            json!({"from":"mcp","session":"m1","call":{"name":"kumikit_threads__wake_me","arguments":{"text":"cmd wake","afterCommand":["sh","-c","echo hi"]}}}),
            json!({"from":"mcp","session":"m1","call":{"name":"kumikit_threads__wake_me","arguments":{"text":"peer done, continue","afterThread":t_peer,"onlyOnSuccess":true}}}),
            json!({"from":"mcp","session":"m1","call":{"name":"kumikit_threads__message_thread","arguments":{"thread":t_peer,"text":"please run checks"}}}),
            json!({"from":"agent","message":{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}}),
            // Turn 2: woken by the after_turn deferred trigger!
            json!({"from":"client","message":{"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{}}}),
            json!({"from":"mcp","session":"m1","call":{"name":"kumikit_threads__read_thread","arguments":{"thread":t_peer}}}),
            json!({"from":"agent","message":{"jsonrpc":"2.0","id":4,"result":{"stopReason":"end_turn"}}}),
        ],
    );

    let t_main = core.call(
        "thread.create",
        json!({ "workspace": ws, "provider": "test.main-agent/agent" }),
    )["thread"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let topic_main = format!("thread:{t_main}");
    core.call(
        "events.subscribe",
        json!({ "topic": topic_main, "after": 0 }),
    );
    core.call(
        "thread.send",
        json!({ "thread": t_main, "input": { "text": "start" } }),
    );

    let deadline = Instant::now() + DEADLINE;
    let mut saw_message_approval = false;
    let mut saw_spawn_denied = false;
    let mut turns_done = 0;
    let mut final_text = String::new();

    while turns_done < 2 {
        let e = core.event(&topic_main, deadline);
        match e["kind"].as_str() {
            Some("approval.requested") => {
                // `message_thread` has effect = write -> approval required!
                let aid = e["data"]["approval"]["id"].as_str().unwrap().to_owned();
                let summary = e["data"]["approval"]["summary"].as_str().unwrap_or("");
                assert!(summary.contains("message_thread"), "{e}");
                saw_message_approval = true;
                core.call(
                    "thread.respondApproval",
                    json!({ "approval": aid, "decision": "allow" }),
                );
            }
            Some("tool.finished") => {
                if e["data"]["ok"] == json!(false) {
                    saw_spawn_denied = true;
                }
            }
            Some("text.done") => {
                final_text = e["data"]["text"].as_str().unwrap_or_default().to_owned();
            }
            Some("turn.ended") => {
                assert_eq!(e["data"]["outcome"], "done", "{e}");
                turns_done += 1;
            }
            _ => {}
        }
    }

    assert!(
        saw_message_approval,
        "message_thread must wait for approval"
    );
    assert!(
        saw_spawn_denied,
        "afterCommand wake_me without spawn permission must fail"
    );
    assert!(
        final_text.contains("peer finished work"),
        "turn 2 read_thread should see peer output: {final_text}"
    );

    let snap = core.call("thread.get", json!({ "thread": t_main }));
    assert_eq!(snap["thread"]["title"], "Coordinate with peer");
    assert_eq!(snap["thread"]["titleSource"], "agent");
}

#[test]
fn wake_me_after_command_runs_when_spawn_granted_and_user_title_is_preserved() {
    let bins = Bins::locate();
    let mut core = Core::start(&bins);
    let shell = if cfg!(windows) { "cmd" } else { "sh" };
    install_acp_and_threads(&mut core, &bins, Some(shell));

    let ws = core.call(
        "workspace.open",
        json!({ "path": core.workspace.to_string_lossy() }),
    )["workspace"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let argv = if cfg!(windows) {
        json!(["cmd", "/C", "echo build-green"])
    } else {
        json!(["sh", "-c", "echo build-green"])
    };

    install_fake_agent(
        &mut core,
        &bins,
        "test.cmd-agent",
        &[
            json!({"from":"client","message":{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}}),
            json!({"from":"agent","message":{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}}),
            json!({"from":"client","message":{"jsonrpc":"2.0","id":2,"method":"session/new","params":{}}}),
            json!({"from":"agent","message":{"jsonrpc":"2.0","id":2,"result":{"sessionId":"c1"}}}),
            json!({"from":"client","message":{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{}}}),
            json!({"from":"mcp","session":"c1","call":{"name":"kumikit_threads__suggest_title","arguments":{"title":"Should not override"}}}),
            json!({"from":"mcp","session":"c1","call":{"name":"kumikit_threads__wake_me","arguments":{"text":"build done","afterCommand":argv,"timeoutS":30}}}),
            json!({"from":"agent","message":{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}}),
            json!({"from":"client","message":{"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{}}}),
            json!({"from":"agent","message":{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"c1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"received build wake"}}}}}),
            json!({"from":"agent","message":{"jsonrpc":"2.0","id":4,"result":{"stopReason":"end_turn"}}}),
        ],
    );

    let thread = core.call(
        "thread.create",
        json!({ "workspace": ws, "provider": "test.cmd-agent/agent", "permissionMode": "full_access" }),
    )["thread"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // User renames thread -> locks titleSource to user.
    core.call(
        "thread.update",
        json!({ "thread": thread, "title": "My custom title" }),
    );

    let topic = format!("thread:{thread}");
    core.call("events.subscribe", json!({ "topic": topic, "after": 0 }));
    core.call(
        "thread.send",
        json!({ "thread": thread, "input": { "text": "watch build" } }),
    );

    let deadline = Instant::now() + DEADLINE;
    let mut turns_done = 0;
    let mut wake_prompt = String::new();
    while turns_done < 2 {
        let e = core.event(&topic, deadline);
        match e["kind"].as_str() {
            Some("turn.started") if turns_done == 1 => {
                wake_prompt = e["data"]["input"]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
            }
            Some("turn.ended") => {
                assert_eq!(e["data"]["outcome"], "done", "{e}");
                turns_done += 1;
            }
            _ => {}
        }
    }

    assert!(wake_prompt.contains("build done"), "{wake_prompt}");
    assert!(wake_prompt.contains("exited 0"), "{wake_prompt}");
    assert!(wake_prompt.contains("build-green"), "{wake_prompt}");

    let snap = core.call("thread.get", json!({ "thread": thread }));
    assert_eq!(snap["thread"]["title"], "My custom title");
    assert_eq!(snap["thread"]["titleSource"], "user");
}
