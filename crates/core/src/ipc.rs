//! 守护进程 IPC：Unix 域套接字（Windows 为 127.0.0.1 回环 TCP），换行分隔 JSON。
//!
//! 请求：`{"id":1,"cmd":"call","plugin":"social","args":["whoami"]}`
//! 响应：`{"id":1,"ok":true,"output":...}` 或 `{"id":1,"ok":false,"error":"..."}`
//! 订阅：`{"id":2,"cmd":"subscribe","topics":["tunnel/","social/"]}`，随后服务端推送
//!       `{"push":true,"topic":"...","payload":{...}}`

use crate::config::Paths;
use serde_json::{json, Value};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

#[cfg(unix)]
pub type IpcStream = tokio::net::UnixStream;
#[cfg(windows)]
pub type IpcStream = tokio::net::TcpStream;

pub enum IpcListener {
    #[cfg(unix)]
    Unix(tokio::net::UnixListener),
    #[cfg(windows)]
    Tcp(tokio::net::TcpListener),
}

impl IpcListener {
    pub fn bind(paths: &Paths) -> std::io::Result<IpcListener> {
        paths.ensure()?;
        #[cfg(unix)]
        {
            let p = paths.ipc_socket();
            let _ = std::fs::remove_file(&p);
            let l = tokio::net::UnixListener::bind(&p)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                // 仅本人可访问
                let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
            }
            Ok(IpcListener::Unix(l))
        }
        #[cfg(windows)]
        {
            let l = std::net::TcpListener::bind("127.0.0.1:0")?;
            let port = l.local_addr()?.port();
            std::fs::write(paths.ipc_socket(), port.to_string())?;
            l.set_nonblocking(true)?;
            Ok(IpcListener::Tcp(tokio::net::TcpListener::from_std(l)?))
        }
    }

    pub async fn accept(&self) -> std::io::Result<IpcStream> {
        match self {
            #[cfg(unix)]
            IpcListener::Unix(l) => l.accept().await.map(|(s, _)| s),
            #[cfg(windows)]
            IpcListener::Tcp(l) => l.accept().await.map(|(s, _)| s),
        }
    }

    pub fn cleanup(&self, paths: &Paths) {
        #[cfg(unix)]
        {
            let _ = std::fs::remove_file(paths.ipc_socket());
        }
        #[cfg(windows)]
        {
            let _ = std::fs::remove_file(paths.ipc_socket());
        }
    }
}

pub async fn connect(paths: &Paths) -> std::io::Result<IpcStream> {
    #[cfg(unix)]
    {
        tokio::net::UnixStream::connect(paths.ipc_socket()).await
    }
    #[cfg(windows)]
    {
        let port: u16 = std::fs::read_to_string(paths.ipc_socket())?.trim().parse().unwrap_or(0);
        tokio::net::TcpStream::connect(("127.0.0.1", port)).await
    }
}

/// 守护进程是否在运行（能连上 IPC）。
pub async fn daemon_alive(paths: &Paths) -> bool {
    matches!(tokio::time::timeout(Duration::from_millis(500), connect(paths)).await, Ok(Ok(_)))
}

/// 确保守护进程在运行；未运行则后台拉起并等待 IPC 就绪。
pub async fn ensure_daemon(paths: &Paths) -> anyhow::Result<()> {
    if daemon_alive(paths).await {
        return Ok(());
    }
    paths.ensure()?;
    let exe = std::env::current_exe()?;
    let log = std::fs::OpenOptions::new().create(true).append(true).open(paths.daemon_log())?;
    let log2 = log.try_clone()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--data-dir").arg(&paths.root).arg("daemon");
    cmd.stdin(Stdio::null()).stdout(Stdio::from(log)).stderr(Stdio::from(log2));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    let mut child = cmd.spawn().map_err(|e| anyhow::anyhow!("启动守护进程失败: {e}"))?;
    // 最多等待 20 秒
    for _ in 0..200 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if daemon_alive(paths).await {
            return Ok(());
        }
        if let Ok(Some(status)) = child.try_wait() {
            let tail = tail_of_log(paths, 2000);
            anyhow::bail!("守护进程启动后立即退出（{status}）。日志末尾:\n{tail}");
        }
    }
    let tail = tail_of_log(paths, 2000);
    anyhow::bail!("等待守护进程就绪超时。日志末尾:\n{tail}");
}

fn tail_of_log(paths: &Paths, max: usize) -> String {
    let s = std::fs::read_to_string(paths.daemon_log()).unwrap_or_default();
    let start = s.len().saturating_sub(max);
    let mut start = start;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].to_string()
}

/// 向守护进程发送单个请求并打印结果（供 CLI 使用）。
/// 返回 (ok, output/error)。
pub async fn request(paths: &Paths, req: Value) -> anyhow::Result<Value> {
    let stream = connect(paths).await.map_err(|e| anyhow::anyhow!("连接守护进程失败: {e}"))?;
    let (rd, mut wr) = tokio::io::split(stream);
    let mut line = serde_json::to_string(&req)?;
    line.push('\n');
    wr.write_all(line.as_bytes()).await?;
    wr.flush().await?;
    let mut reader = BufReader::new(rd);
    let mut buf = String::new();
    let n = tokio::time::timeout(Duration::from_secs(120), reader.read_line(&mut buf)).await??;
    if n == 0 {
        anyhow::bail!("守护进程关闭了连接");
    }
    Ok(serde_json::from_str(buf.trim()).unwrap_or_else(|_| json!({"ok": false, "error": "守护进程返回非法 JSON"})))
}

/// 订阅事件流：打印每条推送，直到 Ctrl-C 或对端关闭。
pub async fn subscribe(paths: &Paths, topics: Vec<String>, raw: bool) -> anyhow::Result<()> {
    let stream = connect(paths).await.map_err(|e| anyhow::anyhow!("连接守护进程失败: {e}"))?;
    let (rd, mut wr) = tokio::io::split(stream);
    let req = json!({"id": 1, "cmd": "subscribe", "topics": topics});
    let mut line = serde_json::to_string(&req)?;
    line.push('\n');
    wr.write_all(line.as_bytes()).await?;
    wr.flush().await?;
    let mut reader = BufReader::new(rd);
    let mut buf = String::new();
    loop {
        buf.clear();
        let n = tokio::select! {
            r = reader.read_line(&mut buf) => r?,
            _ = tokio::signal::ctrl_c() => break,
        };
        if n == 0 {
            break;
        }
        let v: Value = match serde_json::from_str(buf.trim()) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if v.get("push").and_then(Value::as_bool) != Some(true) {
            if v.get("ok").and_then(Value::as_bool) == Some(false) {
                anyhow::bail!("{}", v.get("error").and_then(Value::as_str).unwrap_or("订阅失败"));
            }
            continue;
        }
        let topic = v.get("topic").and_then(Value::as_str).unwrap_or("");
        let payload = v.get("payload").cloned().unwrap_or(Value::Null);
        if raw {
            println!("{}", json!({"topic": topic, "payload": payload}));
            continue;
        }
        print_push(topic, &payload);
        // 让输出立即可见
        use std::io::Write;
        let _ = std::io::stdout().flush();
    }
    Ok(())
}

fn print_push(topic: &str, payload: &Value) {
    // 约定：payload 带 ts_ms 时加时间前缀；带 text 时优先打印 text
    let ts = payload
        .get("ts_ms")
        .and_then(Value::as_u64)
        .map(crate::util::fmt_ts)
        .unwrap_or_else(|| crate::util::fmt_ts(crate::util::now_ms()));
    match payload.get("text").and_then(Value::as_str) {
        Some(text) => println!("[{ts}] [{topic}] {text}"),
        None => println!("[{ts}] [{topic}] {}", serde_json::to_string(payload).unwrap_or_default()),
    }
}

/// 服务端：处理一条客户端连接。
pub async fn serve_conn<S>(stream: S, rt: std::sync::Arc<crate::runtime::RuntimeHandle>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (rd, mut wr) = tokio::io::split(stream);
    let mut reader = BufReader::new(rd);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let req: Value = match serde_json::from_str(line.trim()) {
            Ok(v) => v,
            Err(e) => {
                let _ = wr.write_all(format!("{}\n", json!({"ok": false, "error": format!("非法 JSON: {e}")})).as_bytes()).await;
                continue;
            }
        };
        let id = req.get("id").cloned().unwrap_or(json!(0));
        let cmd = req.get("cmd").and_then(Value::as_str).unwrap_or("").to_string();
        if cmd == "subscribe" {
            let topics: Vec<String> = req
                .get("topics")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                .unwrap_or_default();
            let mut rx = rt.shared.events_tx.subscribe();
            let ok_line = format!("{}\n", json!({"id": id, "ok": true, "output": "subscribed"}));
            if wr.write_all(ok_line.as_bytes()).await.is_err() {
                break;
            }
            loop {
                match rx.recv().await {
                    Ok((topic, payload)) => {
                        if !topics.is_empty() && !topics.iter().any(|t| topic.starts_with(t.as_str())) {
                            continue;
                        }
                        let msg = format!("{}\n", json!({"push": true, "topic": topic, "payload": payload}));
                        if wr.write_all(msg.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
            break;
        }
        let resp = rt.dispatch_ipc(&req).await;
        let mut resp = resp;
        resp["id"] = id;
        let out = format!("{}\n", resp);
        if wr.write_all(out.as_bytes()).await.is_err() {
            break;
        }
        if cmd == "stop" && resp.get("ok").and_then(Value::as_bool) == Some(true) {
            break;
        }
    }
}