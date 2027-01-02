//! Rust 原生 WebRTC 传输层：ICE / DTLS-SRTP / H.264 RTP 打包 / DataChannel 全部在 Rust 内完成。
//!
//! - 视频：复用 VideoToolbox 硬件 H.264（Annex-B 帧）→ `TrackLocalStaticSample` 打包为 RFC 6184 RTP；
//! - 数据：`input`（鼠标/键盘/滚轮/文本，低延迟非可靠模式）与 `clipboard`（剪贴板读写）DataChannel；
//! - 拥塞反馈：`write_sample` 写入耗时反馈给 `AimdRateController`，动态调整编码码率；
//! - 信令：由同进程 HTTP 服务暴露 `/rtc/offer`、`/rtc/candidates`、`/rtc/close`、`/rtc/status`。

use super::*;
use async_trait::async_trait;
use bytes::Bytes;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::{MediaStreamTrack, Sample};
use webrtc::peer_connection::{
    MediaEngine, MIME_TYPE_H264, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
    RTCConfigurationBuilder, RTCIceCandidateInit, RTCIceGatheringState,
    RTCIceServer, RTCPeerConnectionState, RTCSessionDescription, Registry, SettingEngineBuilder,
    register_default_interceptors,
};
use webrtc::rtp_transceiver::{
    RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use webrtc::runtime::{Runtime, default_runtime};

#[derive(Clone, Debug, Default)]
struct IceCfg {
    urls: Vec<String>,
    username: String,
    credential: String,
}

fn ice_from_env() -> Vec<IceCfg> {
    let urls: Vec<String> = std::env::var("STARDUST_ASSIST_ICE_SERVERS").unwrap_or_default()
        .split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    if urls.is_empty() { return Vec::new(); }
    vec![IceCfg {
        urls,
        username: std::env::var("STARDUST_ASSIST_TURN_USER").unwrap_or_default(),
        credential: std::env::var("STARDUST_ASSIST_TURN_PASS").unwrap_or_default(),
    }]
}

fn ice_from_req(req: &Value) -> Vec<IceCfg> {
    let mut out = Vec::new();
    if let Some(arr) = req.get("ice_servers").and_then(Value::as_array) {
        for item in arr {
            let urls: Vec<String> = match item.get("urls") {
                Some(Value::String(s)) => vec![s.clone()],
                Some(Value::Array(a)) => a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect(),
                _ => continue,
            };
            if urls.is_empty() { continue; }
            out.push(IceCfg {
                urls,
                username: item.get("username").and_then(Value::as_str).unwrap_or("").to_string(),
                credential: item.get("credential").and_then(Value::as_str).unwrap_or("").to_string(),
            });
        }
    }
    if out.is_empty() { ice_from_env() } else { out }
}

fn local_ip() -> String {
    if let Ok(ip) = std::env::var("STARDUST_ASSIST_RTC_IP") {
        if !ip.trim().is_empty() { return ip.trim().to_string(); }
    }
    std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| { s.connect("8.8.8.8:80")?; s.local_addr() })
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".to_string())
}

fn clipboard_get() -> String {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("pbpaste").output().map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default()
    }
    #[cfg(not(target_os = "macos"))]
    { String::new() }
}

fn clipboard_set(text: &str) {
    #[cfg(target_os = "macos")]
    {
        use std::io::Write;
        if let Ok(mut c) = std::process::Command::new("pbcopy").stdin(std::process::Stdio::piped()).spawn() {
            if let Some(mut stdin) = c.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = c.wait();
        }
    }
    #[cfg(not(target_os = "macos"))]
    { let _ = text; }
}

fn handle_dc_message(dc: &Arc<dyn DataChannel>, label: &str, data: &[u8], view_only: &Arc<AtomicBool>) {
    let text = String::from_utf8_lossy(data);
    match label {
        "input" => {
            if view_only.load(Ordering::Relaxed) { return; }
            let ev: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            if ev.get("type").and_then(Value::as_str) == Some("ping") { return; }
            let _ = platform::inject_event(&ev);
        }
        "clipboard" => {
            let ev: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            match ev.get("type").and_then(Value::as_str) {
                Some("get") => {
                    let resp = json!({"type":"clipboard","text":clipboard_get()}).to_string();
                    let dc = dc.clone();
                    let rt = default_runtime();
                    if let Some(rt) = rt {
                        rt.spawn(Box::pin(async move { let _ = dc.send_text(&resp).await; }));
                    }
                }
                Some("set") => {
                    if view_only.load(Ordering::Relaxed) { return; }
                    if let Some(t) = ev.get("text").and_then(Value::as_str) { clipboard_set(t); }
                }
                _ => {}
            }
        }
        _ => {}
    }
}

fn spawn_dc_reader(dc: Arc<dyn DataChannel>, view_only: Arc<AtomicBool>) {
    let rt = match default_runtime() { Some(r) => r, None => return };
    rt.spawn(Box::pin(async move {
        let label = dc.label().await.unwrap_or_default();
        loop {
            match dc.poll().await {
                Some(DataChannelEvent::OnOpen) => {
                    if label == "clipboard" {
                        let hello = json!({"type":"clipboard","text":clipboard_get()}).to_string();
                        let _ = dc.send_text(&hello).await;
                    }
                }
                Some(DataChannelEvent::OnMessage(msg)) => {
                    handle_dc_message(&dc, &label, &msg.data, &view_only);
                }
                Some(DataChannelEvent::OnClose) | None => break,
                _ => {}
            }
        }
    }));
}

struct RtcHandler {
    gather_done: Arc<AtomicBool>,
    state: Arc<Mutex<String>>,
    view_only: Arc<AtomicBool>,
}

#[async_trait]
impl PeerConnectionEventHandler for RtcHandler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            self.gather_done.store(true, Ordering::SeqCst);
        }
    }
    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        if let Ok(mut s) = self.state.lock() { *s = format!("{state}"); }
    }
    async fn on_ice_connection_state_change(&self, state: webrtc::peer_connection::RTCIceConnectionState) {
        log::debug!("native rtc ice state: {state}");
    }
    async fn on_data_channel(&self, dc: Arc<dyn DataChannel>) {
        spawn_dc_reader(dc, self.view_only.clone());
    }
}

struct RtcSession {
    pc: Arc<dyn PeerConnection>,
    track: Arc<TrackLocalStaticSample>,
    ssrc: u32,
    payload_type: u8,
    state: Arc<Mutex<String>>,
    pending: Mutex<Option<Arc<H264Frame>>>,
    sending: AtomicBool,
    connected: AtomicBool,
    frames: AtomicU64,
    bytes: AtomicU64,
    last_write_ms: AtomicU32,
    shared: Weak<Shared>,
    tokio: tokio::runtime::Handle,
    created: Instant,
}

impl RtcSession {
    fn enqueue(self: &Arc<Self>, frame: &Arc<H264Frame>) {
        if !self.connected.load(Ordering::Relaxed) { return; }
        *self.pending.lock().unwrap_or_else(|e| e.into_inner()) = Some(frame.clone());
        if self.sending.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            let s = self.clone();
            // 在持久化 Tokio 多线程运行时上派发，任务不会随信令 block_on 结束而取消
            self.tokio.spawn(async move { s.drain().await });
        }
    }

    async fn drain(self: Arc<Self>) {
        loop {
            let frame = self.pending.lock().unwrap_or_else(|e| e.into_inner()).take();
            let Some(frame) = frame else {
                self.sending.store(false, Ordering::Release);
                if self.pending.lock().unwrap_or_else(|e| e.into_inner()).is_some()
                    && self.sending.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok()
                {
                    continue;
                }
                break;
            };
            let fps = self.shared.upgrade().map(|s| s.cfg.lock().unwrap_or_else(|e| e.into_inner()).fps.max(1)).unwrap_or(30);
            let sample = Sample::new(Instant::now())
                .with_data(Bytes::from(frame.annexb.clone()))
                .with_duration(Duration::from_millis((1000 / fps.max(1)) as u64));
            let t0 = Instant::now();
            let res = self.track.sample_writer(self.ssrc, self.payload_type).write_sample(&sample).await;
            let ms = t0.elapsed().as_millis().min(u32::MAX as u128) as u32;
            self.last_write_ms.store(ms, Ordering::Relaxed);
            if res.is_err() { break; }
            self.frames.fetch_add(1, Ordering::Relaxed);
            self.bytes.fetch_add(frame.annexb.len() as u64, Ordering::Relaxed);
            if let Some(sh) = self.shared.upgrade() {
                sh.rate.feedback(ms, ms > 60);
            }
        }
    }

    fn stats(&self) -> Value {
        json!({
            "state": self.state.lock().map(|s| s.clone()).unwrap_or_default(),
            "frames": self.frames.load(Ordering::Relaxed),
            "bytes": self.bytes.load(Ordering::Relaxed),
            "last_write_ms": self.last_write_ms.load(Ordering::Relaxed),
            "connected": self.connected.load(Ordering::Relaxed),
            "age_s": self.created.elapsed().as_secs(),
        })
    }
}

pub struct NativeRtc {
    rt: Arc<dyn Runtime>,
    tokio_rt: tokio::runtime::Runtime,
    sessions: Mutex<HashMap<String, Arc<RtcSession>>>,
}

impl NativeRtc {
    pub fn new() -> Result<Self, String> {
        let rt = default_runtime().ok_or_else(|| "WebRTC 运行时不可用".to_string())?;
        let tokio_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2).thread_name("stardust-rtc").enable_all().build()
            .map_err(|e| format!("创建 WebRTC 运行时失败: {e}"))?;
        Ok(NativeRtc { rt, tokio_rt, sessions: Mutex::new(HashMap::new()) })
    }

    fn close_locked(&self, sid: &str) {
        let removed = self.sessions.lock().unwrap_or_else(|e| e.into_inner()).remove(sid);
        if let Some(s) = removed {
            s.connected.store(false, Ordering::Relaxed);
            if let Some(sh) = s.shared.upgrade() { sh.h264_clients.fetch_sub(1, Ordering::Relaxed); }
            let pc = s.pc.clone();
            let _g = self.tokio_rt.enter();
            let _ = self.rt.block_on(Box::pin(async move { let _ = pc.close().await; }));
        }
    }

    /// 处理浏览器 Offer，返回 Answer SDP（候选已嵌入）。
    pub fn offer(self: &Arc<Self>, sh: &Arc<Shared>, view_only: &Arc<AtomicBool>, req: &Value) -> Result<String, String> {
        let sid = req.get("sid").and_then(Value::as_str).unwrap_or("default").to_string();
        let sdp = req.get("sdp").and_then(Value::as_str).ok_or_else(|| "缺少 sdp".to_string())?.to_string();
        let typ = req.get("type").and_then(Value::as_str).unwrap_or("offer");
        let ice: Vec<IceCfg> = ice_from_req(req);
        self.close(&sid);

        let gather_done = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new("new".to_string()));
        let slot: Arc<Mutex<Option<Result<(Arc<dyn PeerConnection>, Arc<TrackLocalStaticSample>, u32, u8, String), String>>>> = Arc::new(Mutex::new(None));
        let rt = self.rt.clone();
        let view_only2 = view_only.clone();
        let gather2 = gather_done.clone();
        let state2 = state.clone();
        let slot2 = slot.clone();
        let ip = local_ip();
        let typ2 = typ.to_string();

        let _g = self.tokio_rt.enter();
        self.tokio_rt.block_on(Box::pin(async move {
            let res: Result<(Arc<dyn PeerConnection>, Arc<TrackLocalStaticSample>, u32, u8, String), String> = async {
                let mut media = MediaEngine::default();
                let video_codec = webrtc::rtp_transceiver::RTCRtpCodecParameters::default()
                    .with_rtp_codec(
                        webrtc::rtp_transceiver::RTCRtpCodec::default()
                            .with_mime_type(MIME_TYPE_H264.to_owned())
                            .with_clock_rate(90000)
                            .with_channels(0)
                            .with_sdp_fmtp_line("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f".to_owned()),
                    )
                    .with_payload_type(102);
                media.register_codec(video_codec.clone(), RtpCodecKind::Video).map_err(|e| e.to_string())?;
                let registry = register_default_interceptors(Registry::new(), &mut media).map_err(|e| e.to_string())?;
                let ice_servers: Vec<RTCIceServer> = ice.into_iter().map(|c| {
                    let mut s = RTCIceServer::default().with_urls(c.urls);
                    if !c.username.is_empty() { s = s.with_username(c.username); }
                    if !c.credential.is_empty() { s = s.with_credential(c.credential); }
                    s
                }).collect();
                let config = RTCConfigurationBuilder::new().with_ice_servers(ice_servers).build();
                let handler = Arc::new(RtcHandler { gather_done: gather2, state: state2, view_only: view_only2 });
                let pc_impl = PeerConnectionBuilder::new()
                    .with_configuration(config)
                    .with_media_engine(media)
                    .with_setting_engine(SettingEngineBuilder::new().build())
                    .with_interceptor_registry(registry)
                    .with_handler(handler)
                    .with_runtime(rt.clone())
                    .with_udp_addrs(vec![format!("{ip}:0")])
                    .build().await.map_err(|e| e.to_string())?;
                let pc: Arc<dyn PeerConnection> = Arc::new(pc_impl);

                // 输入 / 剪贴板 DataChannel：由浏览器/客户端在 Offer 中创建（保证 SDP 含 application m-line），
                // 本端在 on_data_channel 中接管消息处理（input 注入、clipboard 读写）。
                let _ = view_only;

                // 视频轨：VideoToolbox H.264 Annex-B → TrackLocalStaticSample
                let ssrc = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(1) ^ 0x5354_4e52).max(1);
                let track = Arc::new(TrackLocalStaticSample::new(
                    Instant::now(),
                    MediaStreamTrack::new(
                        "stardust-assist-video".to_string(),
                        "stardust-assist-screen".to_string(),
                        "screen".to_string(),
                        RtpCodecKind::Video,
                        vec![RTCRtpEncodingParameters::default()
                            .with_rtp_coding_parameters(RTCRtpCodingParameters::default().with_ssrc(ssrc))
                            .with_codec(video_codec.rtp_codec.clone())],
                    ),
                ).map_err(|e| e.to_string())?);
                let sender = pc.add_track(track.clone() as Arc<dyn TrackLocal>).await.map_err(|e| e.to_string())?;

                let remote = if typ2 == "offer" { RTCSessionDescription::offer(sdp) } else { RTCSessionDescription::answer(sdp) };
                pc.set_remote_description(remote.map_err(|e| e.to_string())?).await.map_err(|e| e.to_string())?;
                let answer = pc.create_answer(None).await.map_err(|e| e.to_string())?;
                pc.set_local_description(answer).await.map_err(|e| e.to_string())?;
                // 协商完成后取实际协商到的 H264 payload type（由 Answer SDP 决定，可能是 101/102/...）
                let params = sender.get_parameters().await.map_err(|e| e.to_string())?;
                let pt = params.rtp_parameters.codecs.iter().find(|c| c.rtp_codec.mime_type.eq_ignore_ascii_case("video/h264"))
                    .or_else(|| params.rtp_parameters.codecs.first())
                    .map(|c| c.payload_type).ok_or_else(|| "未协商到 H264 编码".to_string())?;
                // 等待 ICE 候选收集完成（最多 3 秒），候选嵌入 Answer SDP
                let mut waited = 0u64;
                while !gather_done.load(Ordering::SeqCst) && waited < 3000 {
                    rt.sleep(Duration::from_millis(50)).await;
                    waited += 50;
                }
                let local = pc.local_description().await.ok_or_else(|| "生成本地 SDP 失败".to_string())?;
                Ok((pc, track, ssrc, pt, local.sdp))
            }.await;
            *slot2.lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
        }));

        let out = slot.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_else(|| Err("WebRTC 会话超时".into()))?;
        let (pc, track, ssrc, pt, answer_sdp) = out;
        let session = Arc::new(RtcSession {
            pc, track, ssrc, payload_type: pt, state: state.clone(),
            pending: Mutex::new(None), sending: AtomicBool::new(false), connected: AtomicBool::new(false),
            frames: AtomicU64::new(0), bytes: AtomicU64::new(0), last_write_ms: AtomicU32::new(0),
            shared: Arc::downgrade(sh), tokio: self.tokio_rt.handle().clone(), created: Instant::now(),
        });
        self.sessions.lock().unwrap_or_else(|e| e.into_inner()).insert(sid.clone(), session.clone());
        sh.h264_clients.fetch_add(1, Ordering::Relaxed);
        // 连接状态变为 connected 时开始推帧
        let s = session.clone();
        self.tokio_rt.spawn(async move {
            for _ in 0..300 {
                let st = s.state.lock().map(|x| x.clone()).unwrap_or_default();
                let low = st.to_lowercase();
                if low.contains("connected") {
                    s.connected.store(true, Ordering::Relaxed);
                    if let Some(sh) = s.shared.upgrade() { sh.force_key.store(true, Ordering::SeqCst); }
                    break;
                }
                if low.contains("failed") || low.contains("closed") { break; }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });
        Ok(answer_sdp)
    }

    pub fn add_candidates(&self, sid: &str, cands: &Value) -> usize {
        let Some(s) = self.sessions.lock().unwrap_or_else(|e| e.into_inner()).get(sid).cloned() else { return 0; };
        let mut n = 0usize;
        for c in cands.as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
            let cand = c.get("candidate").and_then(Value::as_str).unwrap_or("").to_string();
            if cand.is_empty() { continue; }
            let mut init = RTCIceCandidateInit::default();
            init.candidate = cand;
            init.sdp_mid = c.get("sdpMid").and_then(Value::as_str).map(str::to_string);
            init.sdp_mline_index = c.get("sdpMLineIndex").and_then(Value::as_u64).map(|x| x as u16);
            let pc = s.pc.clone();
            let rt = self.rt.clone();
            let _g = self.tokio_rt.enter();
            let added = Arc::new(AtomicBool::new(false));
            let added2 = added.clone();
            rt.block_on(Box::pin(async move { if pc.add_ice_candidate(init).await.is_ok() { added2.store(true, Ordering::Relaxed); } }));
            if added.load(Ordering::Relaxed) { n += 1; }
        }
        n
    }

    pub fn close(&self, sid: &str) {
        self.close_locked(sid);
    }

    pub fn close_all(&self) {
        let keys: Vec<String> = self.sessions.lock().unwrap_or_else(|e| e.into_inner()).keys().cloned().collect();
        for k in keys { self.close_locked(&k); }
    }

    pub fn push_frame(&self, frame: &Arc<H264Frame>) {
        let list: Vec<Arc<RtcSession>> = self.sessions.lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect();
        for s in list { s.enqueue(frame); }
    }

    pub fn status(&self) -> Value {
        let g = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let mut m = serde_json::Map::new();
        for (k, v) in g.iter() { m.insert(k.clone(), v.stats()); }
        json!({"engine":"rust-webrtc","sessions":g.len(),"detail":Value::Object(m)})
    }
}
