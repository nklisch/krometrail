//! Bounded actual-process MCP harness shared by protocol and live qualification.
#![allow(dead_code)]
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

pub struct McpProcess {
    child: Child,
    input: Option<ChildStdin>,
    messages: mpsc::Receiver<Value>,
    output: Option<std::thread::JoinHandle<()>>,
    errors: Option<std::thread::JoinHandle<String>>,
    pub root: tempfile::TempDir,
    output_gate: Option<mpsc::Sender<()>>,
    next: u64,
    pub modern: bool,
}
enum OutputMode {
    Read,
    PauseAfterResponse,
    PauseAfterByte,
    CloseAfterResponse,
}
impl McpProcess {
    pub fn start() -> Self {
        Self::start_mode(OutputMode::Read, None)
    }
    pub fn start_with_output_paused() -> Self {
        Self::start_mode(OutputMode::PauseAfterResponse, None)
    }
    pub fn start_with_cold_output_paused() -> Self {
        Self::start_mode(OutputMode::PauseAfterByte, None)
    }
    pub fn start_with_closed_output() -> Self {
        Self::start_mode(OutputMode::CloseAfterResponse, None)
    }
    pub fn start_with_input(input: std::fs::File) -> Self {
        Self::start_mode(OutputMode::Read, Some(input.into()))
    }
    fn start_mode(mode: OutputMode, input: Option<Stdio>) -> Self {
        Self::configured(mode, input, |_| {})
    }
    pub fn with_command(configure: impl FnOnce(&mut Command)) -> Self {
        Self::configured(OutputMode::Read, None, configure)
    }
    fn configured(
        mode: OutputMode,
        input: Option<Stdio>,
        configure: impl FnOnce(&mut Command),
    ) -> Self {
        let root = tempfile::tempdir().unwrap();
        let command: Vec<String> = std::env::var("KROMETRAIL_TEST_MCP_COMMAND")
            .ok()
            .map(|s| serde_json::from_str(&s).expect("test command must be a JSON string array"))
            .unwrap_or_else(|| vec![env!("CARGO_BIN_EXE_krometrail").into(), "mcp".into()]);
        let mut server = Command::new(&command[0]);
        server
            .args(&command[1..])
            .env("KROMETRAIL_DATA_DIR", root.path().join("data"))
            .env("KROMETRAIL_FFMPEG_PATH", root.path().join("missing-ffmpeg"))
            .env("HOME", root.path())
            .env("TMPDIR", root.path())
            .stdin(input.unwrap_or_else(Stdio::piped))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        configure(&mut server);
        let mut child = server.spawn().unwrap();
        let input = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (send, messages) = mpsc::channel();
        let (gate_send, gate_recv) = mpsc::channel();
        let paused = matches!(
            mode,
            OutputMode::PauseAfterResponse | OutputMode::PauseAfterByte
        );
        let output_gate = if paused {
            Some(gate_send)
        } else {
            drop(gate_send);
            None
        };
        // The paused modes test a response that cannot be written, so a response must be larger
        // than the pipe and the reader's buffer hold. Shrinking both to their minimum keeps that
        // true however small the tool catalogue becomes.
        #[cfg(target_os = "linux")]
        if paused {
            use std::os::fd::AsRawFd;
            // SAFETY: the descriptor is the child's stdout pipe, owned here for the whole call.
            unsafe { libc::fcntl(stdout.as_raw_fd(), libc::F_SETPIPE_SZ, 4096) };
        }
        let reader_capacity = if paused { 1 } else { 8 * 1024 };
        let output = std::thread::spawn(move || {
            let mut stdout = BufReader::with_capacity(reader_capacity, stdout);
            match mode {
                OutputMode::PauseAfterByte => {
                    let mut first = [0];
                    stdout.read_exact(&mut first).unwrap();
                    send.send(json!({"output_started":true})).unwrap();
                }
                OutputMode::PauseAfterResponse | OutputMode::CloseAfterResponse => {
                    let mut first = String::new();
                    stdout.read_line(&mut first).unwrap();
                    if matches!(mode, OutputMode::CloseAfterResponse) {
                        drop(stdout);
                        send.send(serde_json::from_str(&first).unwrap()).unwrap();
                        return;
                    }
                    send.send(serde_json::from_str(&first).unwrap()).unwrap();
                }
                OutputMode::Read => {}
            }
            if paused {
                let _ = gate_recv.recv();
                // Interrupted output may contain a partial JSON line: drain raw bytes.
                let _ = std::io::copy(&mut stdout, &mut std::io::sink());
                return;
            }
            for line in stdout.lines() {
                let Ok(line) = line else {
                    break;
                };
                let value = serde_json::from_str(&line).expect("stdout must contain JSON-RPC only");
                if send.send(value).is_err() {
                    break;
                }
            }
        });
        let errors = std::thread::spawn(move || {
            let mut s = String::new();
            BufReader::new(stderr).read_to_string(&mut s).unwrap();
            s
        });
        Self {
            child,
            input,
            messages,
            output: Some(output),
            errors: Some(errors),
            root,
            output_gate,
            next: 10,
            modern: true,
        }
    }
    pub fn send(&mut self, message: Value) {
        let input = self.input.as_mut().expect("stdin open");
        writeln!(input, "{message}").unwrap();
        input.flush().unwrap();
    }
    pub fn recv(&self) -> Value {
        self.messages
            .recv_timeout(Duration::from_secs(20))
            .expect("bounded MCP response")
    }
    pub fn request(&mut self, method: &str, mut params: Value) -> Value {
        self.next += 1;
        if self.modern {
            params["_meta"] = metadata("2026-07-28");
        }
        let id = self.next;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        let result = self.recv();
        assert_eq!(result["id"], id);
        result
    }
    pub fn initialize(&mut self, version: &str) -> Value {
        self.modern = false;
        let result=self.request("initialize",json!({"protocolVersion":version,"capabilities":{},"clientInfo":{"name":"qualification","version":"1"}}));
        self.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        result
    }
    pub fn tools(&mut self) -> Vec<Value> {
        let mut tools = Vec::new();
        let mut cursor = None;
        loop {
            let params = cursor
                .take()
                .map_or(json!({}), |c: Value| json!({"cursor":c}));
            let page = self.request("tools/list", params);
            let result = &page["result"];
            let entries = result["tools"].as_array().expect("tools page");
            if self.modern {
                assert!(serde_json::to_vec(result).unwrap().len() <= 192 * 1024);
                assert!(entries.len() <= 8);
                assert_eq!(result["resultType"], "complete");
                assert_eq!(result["ttlMs"], 60000);
                assert_eq!(result["cacheScope"], "private");
            } else {
                assert!(result.get("resultType").is_none());
                assert!(result.get("ttlMs").is_none());
                assert!(result.get("cacheScope").is_none());
                assert!(result.get("nextCursor").is_none());
            }
            tools.extend(entries.iter().cloned());
            cursor = result.get("nextCursor").cloned();
            if cursor.is_none() {
                break;
            }
        }
        assert!(
            tools
                .windows(2)
                .all(|p| p[0]["name"].as_str().unwrap() < p[1]["name"].as_str().unwrap())
        );
        tools
    }
    pub fn finish(&mut self, success: bool) -> String {
        self.input.take();
        let end = Instant::now() + Duration::from_secs(35);
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < end, "MCP process did not exit after EOF");
            // Test harness child supervision, not agent-job polling.
            std::thread::sleep(Duration::from_millis(10));
        };
        self.output_gate.take();
        self.output.take().unwrap().join().unwrap();
        let stderr = self.errors.take().unwrap().join().unwrap();
        assert_eq!(status.success(), success, "{stderr}");
        stderr
    }
    pub fn pid(&self) -> u32 {
        self.child.id()
    }
}
impl Drop for McpProcess {
    fn drop(&mut self) {
        self.input.take();
        self.output_gate.take();
        let deadline = Instant::now() + Duration::from_secs(35);
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(t) = self.output.take() {
            let _ = t.join();
        }
        if let Some(t) = self.errors.take() {
            let _ = t.join();
        }
    }
}
pub fn metadata(version: &str) -> Value {
    json!({"io.modelcontextprotocol/protocolVersion":version,"io.modelcontextprotocol/clientCapabilities":{}})
}
