use crate::{net::Route, quality::Settings, video::Format};
use connect_link::{Device, Id, NodePolicy, PolicyResult, Roster, SignedUpdate};
use serde::{Deserialize, Serialize};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicIsize, Ordering},
    },
    time::Instant,
};
use tokio::sync::mpsc;
use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

pub fn build() -> u64 {
    env!("CONNECT_BUILD").parse().expect("build number")
}
pub const WAKE: u32 = WM_APP + 9;
pub const MAX_MESSAGE: usize = 300;
pub fn clean_message(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() && !matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        .take(MAX_MESSAGE)
        .collect::<String>()
        .trim()
        .to_string()
}
pub use crate::controller::{Access, Pad, PadState, Rumble};
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    pub name: String,
    pub settings: Settings,
    pub access: Access,
    pub manual_updates: bool,
    pub no_logs: bool,
    pub sensitivity: Option<u16>,
    pub playback_swap: bool,
    pub quiet_chat: bool,
    pub dark: bool,
    pub minimize_to_tray: bool,
    pub auto_lan: bool,
    pub system_network: bool,
    pub feedback: crate::haptics::Settings,
}
// This is only the initial selection in a grant dialog. Missing wire fields
// and internal authorization checks must never inherit UI defaults.
impl Default for Prefs {
    fn default() -> Self {
        Self {
            name: String::new(),
            settings: Default::default(),
            access: Access {
                sound: true,
                keyboard: true,
                mouse: true,
                pads: true,
            },
            manual_updates: false,
            no_logs: true,
            sensitivity: None,
            playback_swap: false,
            quiet_chat: false,
            dark: false,
            minimize_to_tray: true,
            auto_lan: true,
            system_network: false,
            feedback: Default::default(),
        }
    }
}
impl Prefs {
    pub fn device(&self, id: Id) -> Device {
        #[cfg(test)]
        let computer = "Connect QA".to_string();
        #[cfg(not(test))]
        let computer = std::env::var("COMPUTERNAME")
            .ok()
            .filter(|v| connect_link::valid_label(v, 63))
            .unwrap_or_else(|| "Windows PC".into());
        Device {
            id,
            name: self.name.clone(),
            computer,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum Input {
    Key {
        vk: u8,
        scan: u8,
        extended: bool,
        down: bool,
    },
    Move(u16, u16),
    Delta(i16, i16),
    Button(u8, bool),
    Wheel(i16, bool),
    Release,
}
impl Input {
    pub(crate) fn releases(self) -> bool {
        matches!(self, Self::Release | Self::Key { down: false, .. } | Self::Button(_, false))
    }

    pub fn permitted(self, a: Access) -> bool {
        match self {
            Self::Key { .. } => a.keyboard,
            Self::Release => true,
            _ => a.mouse,
        }
    }
}
// Per-second counters only. No sample data, endpoint names or contents.
#[derive(Debug, Clone, Copy, Default)]
pub struct SoundMetrics {
    pub mode: &'static str,
    pub packets: u32,
    pub ok: u32,
    pub late: u32,
    pub missing: u32,
    pub active: u32,
    pub callbacks: u32,
    pub io_active: u32,
    pub rate: u32,
    pub channels: u16,
    pub muted: u32,
}
impl SoundMetrics {
    pub fn label(self) -> &'static str {
        match self.mode {
            "off" => "未共享声音",
            "failed" => "声音设备不可用",
            "send" if self.io_active == 0 => "等待主机声音",
            "send" if self.ok == 0 => "声音发送异常",
            "send" => "正在发送声音",
            "wasapi" | "shared" if self.muted & 3 != 0 => "客机已静音",
            "wasapi" | "shared" if self.packets == 0 => "未收到音频",
            "wasapi" | "shared" if self.ok == 0 => "音频未解码",
            "wasapi" | "shared" if self.active == 0 => "收到静音信号",
            "wasapi" | "shared" if self.io_active == 0 => "等待声音输出",
            "wasapi" | "shared" => "声音已输出",
            _ => "正在准备声音",
        }
    }
}
#[derive(Debug, Clone, Copy, Default)]
pub struct Delivery {
    pub wire_kbps: u32,
    pub queue_ms: u32,
    pub stalls: u32,
    // Local successful Present submissions, or their receipts at the host.
    pub present_fps: u32,
}
#[derive(Debug, Clone, Copy, Default)]
pub struct Metrics {
    pub pad_status: u16,
    pub delivery: Option<Delivery>,
    pub audio: SoundMetrics,
    pub route: Route,
    pub rtt: u32,
    pub loss: u32,
    pub kbps: u32,
    pub format: Option<Format>,
    pub fps: u32,
    pub encode_us: u32,
    pub decode_us: u32,
    pub hardware: bool,
    pub hdr: bool,
    pub pads: u8,
    pub effect: bool,
}
/// A local ticket and deadline are kept out of the protocol. The node
/// answers requests in order on this authenticated directory connection.
#[derive(Clone, Copy)]
pub struct PolicyRequest {
    pub ticket: u64,
    pub expires: Instant,
    pub change: Option<(NodePolicy, NodePolicy)>,
}
pub fn reports_allowed(roster: &Roster) -> bool {
    (crate::net::profile().reports || cfg!(test)) && roster.accept_reports
}
pub enum Command {
    Pair(Id, bool),
    GoOnline(Prefs),
    Prefs(Prefs),
    Retry,
    Manage(Id, bool),
    Policy(PolicyRequest),
    ApplyNodeUpgrade { offer: SignedUpdate, expires: Instant },
    Download(SignedUpdate),
    DownloadManual(SignedUpdate),
    UploadLogs(std::path::PathBuf),
    Dial(Device, bool, Access, bool),
    Lan(Device),
    Exit,
}
#[derive(Debug)]
pub enum Action {
    Accept(Access),
    Ready(isize),
    SetAccess(Access),
    Settings(Settings),
    Input(Instant, Input),
    Chat(String),
    Typing(bool),
    End,
    Redraw,
    PauseControl(bool),
    RemoteFocus(bool),
    AudioChanged(bool),
    Feedback(crate::haptics::Settings),
}
#[derive(Default, Debug)]
pub struct Guard {
    stop: AtomicBool,
    // One call only. An incoming request cannot opt this computer in.
    pub(crate) missed_end: MissedEnd,
    pub nearby_requested: AtomicBool,
    pub nearby_agreed: AtomicBool,
    pub(crate) tcp: std::sync::OnceLock<Arc<crate::session::tcp::Link>>,
    #[cfg(test)]
    pub loopback_tcp: AtomicBool,
    pub(crate) realtime: std::sync::OnceLock<Box<crate::session::realtime::Sender>>,
    cancel: tokio::sync::Notify,
    // Per call. The player opens before path selection, but host input
    // cannot be accepted until the first nonzero session timestamp.
    pub(crate) input_ready: AtomicBool,
    pub shield: AtomicBool,
    pub viewer_focused: AtomicBool,
    // Only these two top-level windows can keep the host pointer live.
    // The disconnect prompt reuses the chat HWND and must clear this list.
    host_panels: [AtomicIsize; 2],
}
impl Guard {
    #[cfg(test)]
    pub fn test_tcp(&self) -> bool {
        self.loopback_tcp.load(Ordering::Acquire)
    }
    #[cfg(not(test))]
    pub fn test_tcp(&self) -> bool {
        false
    }
    pub fn host_panels(&self, chat: isize, quick: isize) {
        self.host_panels[0].store(chat, Ordering::Release);
        self.host_panels[1].store(quick, Ordering::Release);
    }
    pub fn permits_pointer(&self, hwnd: isize) -> bool {
        hwnd != 0
            && self
                .host_panels
                .iter()
                .any(|slot| slot.load(Ordering::Acquire) == hwnd)
    }
    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }
    pub(crate) fn attach_tcp(&self, link: Arc<crate::session::tcp::Link>) -> bool {
        if self.tcp.set(link.clone()).is_err() {
            return false;
        }
        if self.stopped() {
            link.close();
            return false;
        }
        true
    }
    pub fn stop(&self) {
        if !self.stop.swap(true, Ordering::AcqRel) {
            if let Some(link) = self.tcp.get() {
                link.close();
            }
            self.cancel.notify_one();
        }
    }
    // One supervisor per call. Notify retains a permit if cancellation races startup.
    pub async fn cancelled(&self) {
        if !self.stopped() {
            self.cancel.notified().await;
        }
    }
}
#[derive(Clone, Debug)]
pub struct Handle {
    pub id: u64,
    pub peer: Device,
    pub hosting: bool,
    pub incoming: bool,
    pub tx: mpsc::Sender<Action>,
    pub guard: Arc<Guard>,
}
impl Handle {
    pub fn issue(&self, action: Action) -> bool {
        if matches!(action, Action::End) {
            self.guard.stop();
        }
        // Apply immediately. A queued command must never restore stale focus
        // after the user has already opened or closed a second panel.
        if let Action::PauseControl(paused) = action {
            self.guard.shield.store(paused, Ordering::Release);
        }
        if let Action::RemoteFocus(active) = action {
            self.guard.viewer_focused.store(active, Ordering::Release);
        }
        // During probing nobody consumes this queue. Keeping raw motion
        // would fill it in milliseconds, then a key-up would force a stop.
        // The latest focus/shield values above are reread on activation.
        // Explicit exit, permission changes and chat keep their normal path.
        if !self.hosting
            && matches!(
                action,
                Action::Input(..) | Action::Redraw | Action::PauseControl(_) | Action::RemoteFocus(_)
            )
            && !self.guard.input_ready.load(Ordering::Acquire)
        {
            return true;
        }
        if !self.hosting
            && let Some(fast) = self.guard.realtime.get()
        {
            let sent = match action {
                Action::Input(at, ev) => Some(fast.input(&self.guard, at, ev)),
                Action::PauseControl(true) | Action::RemoteFocus(false) => {
                    if !fast.input(&self.guard, Instant::now(), Input::Release) {
                        self.guard.stop();
                        return false;
                    }
                    None
                }
                _ => None,
            };
            if let Some(ok) = sent {
                if !ok {
                    self.guard.stop();
                }
                return ok;
            }
        }
        // Keep room for releases and control changes on the legacy lane,
        // even if the viewer's high-polling mouse outruns the writer.
        if matches!(action, Action::Input(_, Input::Delta(..) | Input::Move(..)) | Action::Redraw)
            && self.tx.capacity() <= crate::input::CONTROL_RESERVE
        {
            return true;
        }
        let important = matches!(action, Action::Input(_, e) if e.releases())
            || matches!(
                action,
                Action::SetAccess(_) | Action::PauseControl(_) | Action::RemoteFocus(false)
            );
        let ok = self.tx.try_send(action).is_ok();
        if !ok && important {
            self.guard.stop();
        }
        ok
    }
}
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum UploadResult {
    Stored,
    Empty,
    Failed,
    ReceiptFailed,
}
#[derive(Debug)]
pub enum Event {
    LogScan(u64, Option<bool>),
    LogUpload(UploadResult),
    Policy(u64, Option<(NodePolicy, PolicyResult)>),
    NodeUpgrade(Option<SignedUpdate>),
    NodeUpgradeResult(bool),
    Online(Roster),
    Network(&'static str),
    NodeRtt(u32),
    Reachability { ipv6: bool, udp: bool, varies: bool },
    Direct(crate::session::tcp::Attempt),
    PeerRtt(Id, Option<(Route, u32)>),
    Mesh(Id, Option<crate::lan::Stage>),
    Offline,
    Connecting,
    Hardware(String, String, bool),
    Calibration(String, Option<bool>),
    LanOffer(crate::lan::Link),
    LanStage(u64, crate::lan::Stage),
    LanEnd(u64, String),
    Offer(Handle),
    Established(u64, Access),
    Finding(u64, &'static str),
    End(u64, String),
    Chat(u64, String),
    Typing(u64, bool),
    Access(u64, Access),
    Stats(u64, Metrics),
    Alert(String),
    Update(SignedUpdate),
    DownloadDeferred,
    Downloading(u8),
    Staged(crate::install::Staged, bool),
    UpdateError(crate::install::UpdateFailure),
}
// Only the link whose terminal message missed the bounded queue can consume it.
// A later call must never overwrite a previous call's reason, or vice versa.
#[derive(Debug, Default)]
pub(crate) struct MissedEnd(std::sync::Mutex<Option<String>>);
impl MissedEnd {
    pub(crate) fn take(&self) -> Option<String> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}
#[derive(Clone)]
pub struct Events {
    pub tx: crossbeam_channel::Sender<Event>,
    pub hwnd: isize,
}
impl Events {
    pub fn send(&self, e: Event) {
        // Leave room for control, consent and shutdown during a redraw stall.
        if matches!(&e, Event::Stats(..) | Event::NodeRtt(_) | Event::PeerRtt(..) | Event::Typing(..) | Event::Downloading(_))
            && self.tx.len() >= 192
        {
            return;
        }
        if self.tx.try_send(e).is_ok() {
            self.wake();
        }
    }
    // An invitation carries the handle needed to accept, decline *and* recover
    // a missed end. Do not silently throw it away or block a Tokio worker.
    pub(crate) async fn transition(&self, mut event: Event) -> anyhow::Result<()> {
        use crossbeam_channel::TrySendError;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                match self.tx.try_send(event) {
                    Ok(()) => { self.wake(); return Ok(()) }
                    Err(TrySendError::Disconnected(_)) => anyhow::bail!("窗口已关闭"),
                    Err(TrySendError::Full(e)) => event = e,
                }
                self.wake();
                tokio::time::sleep(std::time::Duration::from_millis(12)).await;
            }
        }).await.map_err(|_| anyhow::anyhow!("窗口暂时没有响应，请重试"))?
    }
    pub(crate) fn finish(&self, e: Event, missed: &MissedEnd) {
        match self.tx.try_send(e) {
            Ok(()) => {}
            Err(crossbeam_channel::TrySendError::Full(Event::End(_, s) | Event::LanEnd(_, s))) => {
                *missed.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(s);
            }
            Err(_) => return,
        }
        // The previous wake may have been consumed between try_send and storage.
        self.wake();
    }
    fn wake(&self) {
        if self.hwnd != 0 {
            unsafe {
                if PostMessageW(self.hwnd as _, WAKE, 0, 0) == 0 {
                    use windows_sys::Win32::UI::WindowsAndMessaging::SetTimer;
                    SetTimer(self.hwnd as _, WAKE as usize, 50, None);
                }
            }
        }
    }
}

#[cfg(test)]
mod delivery_tests {
    use super::*;

    fn viewer() -> (Handle, mpsc::Receiver<Action>) {
        let (tx, rx) = mpsc::channel(256);
        let link = Handle {
            id: 1,
            peer: Prefs::default().device(iroh::SecretKey::from_bytes(&[3; 32]).public()),
            hosting: false,
            incoming: false,
            tx,
            guard: Default::default(),
        };
        (link, rx)
    }

    fn key(vk: u8, down: bool) -> Action {
        Action::Input(
            Instant::now(),
            Input::Key {
                vk,
                scan: if vk == 0x11 { 0x1d } else { 0x0f },
                extended: false,
                down,
            },
        )
    }

    #[test]
    fn reconnect_mouse_then_ctrl_or_tab_during_negotiation() {
        for vk in [0x11, 0x09] {
            let (link, mut rx) = viewer();
            // The player already has focus, but path selection and probing
            // still own the session task. No consumer until serve starts.
            link.issue(Action::RemoteFocus(true));
            for _ in 0..6000 {
                link.issue(Action::Input(Instant::now(), Input::Delta(1, -1)));
            }
            link.issue(key(vk, true));
            link.issue(key(vk, false));
            assert!(!link.guard.stopped(), "released vk={vk} during path selection");
            assert!(link.issue(Action::PauseControl(true)));
            assert!(link.issue(Action::RemoteFocus(false)));
            assert!(link.guard.shield.load(Ordering::Acquire));
            assert!(!link.guard.viewer_focused.load(Ordering::Acquire));
            assert!(rx.try_recv().is_err(), "must not replay pre-stream input");
            assert!(link.issue(Action::Chat("hello".into())));
            assert!(matches!(rx.try_recv(), Ok(Action::Chat(_))));
            assert!(link.issue(Action::End));
            assert!(link.guard.stopped());
        }
    }

    #[test]
    fn legacy_motion_burst_preserves_key_up_and_focus_release() {
        let (link, mut rx) = viewer();
        link.guard.input_ready.store(true, Ordering::Release);
        assert!(link.issue(Action::RemoteFocus(true)));
        assert!(link.issue(key(0x11, true)));
        for _ in 0..6000 {
            link.issue(Action::Input(Instant::now(), Input::Delta(1, -1)));
        }
        assert!(link.issue(key(0x11, false)));
        assert!(link.issue(Action::RemoteFocus(false)));
        assert!(!link.guard.stopped());
        let mut steps = vec![];
        while let Ok(action) = rx.try_recv() {
            match action {
                Action::Input(_, Input::Key { down, .. }) => steps.push(down),
                Action::RemoteFocus(false) => break,
                _ => {}
            }
        }
        assert_eq!(steps, [true, false]);
    }

    #[tokio::test]
    async fn critical_transition_waits_for_capacity_and_end_is_recovered_once() {
        let (tx, rx) = crossbeam_channel::bounded(1);
        let e = Events { tx, hwnd: 0 };
        e.send(Event::Connecting);
        let g = Guard::default();
        let other = Guard::default();
        let (result, ()) = tokio::join!(e.transition(Event::Established(4, Default::default())), async {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            assert!(matches!(rx.try_recv(), Ok(Event::Connecting)));
        });
        result.unwrap();
        e.finish(Event::End(4, "done".into()), &g.missed_end);
        e.finish(Event::LanEnd(5, "left".into()), &other.missed_end);
        assert!(matches!(rx.try_recv(), Ok(Event::Established(4, _))));
        assert_eq!(g.missed_end.take().as_deref(), Some("done"));
        assert_eq!(other.missed_end.take().as_deref(), Some("left"));
        assert!(g.missed_end.take().is_none());
        drop(rx);
        assert!(e.transition(Event::Connecting).await.is_err());
    }
}
