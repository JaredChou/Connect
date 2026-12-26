use super::canvas::Box2;
use crate::{
    install::{self, Staged},
    model::*,
};
use connect_link::{Device, Id, Roster, SignedUpdate};
use std::{collections::VecDeque, path::PathBuf, time::Instant};

pub const W: i32 = 900;
pub const H: i32 = 610;
pub const FIRST_W: i32 = 482;
pub const FIRST_H: i32 = 262;
pub const MIN_W: i32 = 742;
pub const MIN_H: i32 = 484;
pub const CW: i32 = 384;
pub const CH: i32 = 488;
// Screen-edge notices are read from further away than a focused editor.
pub const TW: i32 = 388;
pub const TH: i32 = 130;
pub const TOAST_FONT: i32 = 23;
pub const TOAST_RADIUS: i32 = 23;
pub const TOAST_INSET: i32 = 17;
pub const CHAT_FONT: i32 = 18;
pub const QW: i32 = 354;
pub const QH: i32 = 481;
pub const DW: i32 = 354;
pub const DH: i32 = 170;
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Popup {
    #[default]
    Chat,
    Quick,
    Disconnect,
}
impl Popup {
    pub fn size(self) -> (i32, i32) {
        match self {
            Self::Chat => (CW, CH),
            Self::Quick => (QW, QH),
            Self::Disconnect => (DW, DH),
        }
    }
}
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Page {
    Home,
    Settings,
}
pub const SECTIONS: [(i32, &str); 6] = [
    (344, "通用"),
    (383, "画面"),
    (250, "声音"),
    (418, "键鼠与手柄"),
    (313, "共享权限"),
    (297, "诊断"),
];
pub const START: i32 = 117;

pub fn smooth(start: Instant, ms: u64) -> f32 {
    let t = (start.elapsed().as_secs_f32() * 1000. / ms as f32).clamp(0., 1.);
    1. - (1. - t).powi(3)
}
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Tap {
    Min,
    Theme(bool),
    Close,
    Go(Page),
    Name,
    Done,
    Drive,
    MinimizeToTray,
    AutoLan,
    Nearby,
    Physical,
    Copy(Id),
    Jump(usize),
    Connection(Id),
    Lan(Id),
    Pair(Id, bool),
    DisconnectLan,
    Admit(Id),
    Ignore(Id),
    Remove(Id),
    Members,
    NodeSettings,
    ReviewNodeUpgrade,
    PolicyToggle(super::policy::Setting),
    PolicyRead,
    PolicySave,
    View(Id),
    Share(Id),
    Confirm,
    Cancel,
    Refresh,
    Previous,
    Next,
    Access(usize),
    LiveAccess(usize),
    Res(u32),
    Fps(u32),
    Rate(u32),
    Auto,
    HDR,
    Legacy,
    Scale(u16),
    PlaySwap,
    PopSound,
    SendSwap,
    Tones,
    Feedback(crate::haptics::Mode),
    Power(crate::haptics::Strength),
    DriveKind(crate::haptics::Drive),
    ShareEffects,
    Gamepads,
    Vibrate(usize),
    Logging,
    OpenLogs,
    ClearLogs,
    Info,
    Accept,
    End,
    Chat,
    Return,
    Swap,
    CloseChat,
    CloseQuick,
    Send,
    PickCandidate(usize),
    Language,
    Follow,
    Quick,
    AskEnd,
    Pointer,
    Fullscreen,
}
#[derive(Default)]
pub struct Touch {
    pub hover: Option<Tap>,
    pub down: Option<Tap>,
    pub targets: Vec<(Box2, Tap)>,
    pub previous: Option<Tap>,
    pub key: Option<Tap>,
    pub hover_at: Option<Instant>,
    pub action: Option<(Tap, Instant)>,
    pub transitioning: Option<Instant>,
}
impl Touch {
    pub fn motion(&self) -> bool {
        self.hover_at.is_some_and(|a| smooth(a, 110) < 1.)
            || self.action.is_some_and(|(_, a)| smooth(a, 170) < 1.)
            || self.transitioning.is_some_and(|a| smooth(a, 185) < 1.)
    }
    pub fn step(&self, tap: Tap) -> f32 {
        if let Some((t, a)) = self.action {
            if t == tap {
                return smooth(a, 165);
            }
        }
        1.
    }
    pub fn find(&self, x: i32, y: i32) -> Option<Tap> {
        self.targets
            .iter()
            .rev()
            .find_map(|(r, t)| r.hit(x, y).then_some(*t))
    }
}
// A second short line should not leave one or two characters on their own.
// Pay the extra measurements only once per message and monitor scale.
pub(super) fn bubble_text(
    canvas: &super::canvas::Canvas,
    text: &str,
    max: i32,
    font: i32,
) -> (i32, i32) {
    let (mut w, h) = canvas.measure(text, font, max);
    if h > font * 19 / 10 && h <= font * 5 {
        let mut lo = (max * 55 / 100).min(w);
        let mut hi = max;
        while hi - lo > 5 {
            let x = (lo + hi) / 2;
            if canvas.measure(text, font, x).1 <= h {
                hi = x;
            } else {
                lo = x + 1;
            }
        }
        w = w.min(hi + 3);
    }
    (w, h)
}
pub struct Entry {
    pub from_me: bool,
    pub text: String,
    pub time: String,
    size: std::cell::Cell<Option<(u32, i32, i32)>>,
}
impl Entry {
    pub fn size(&self, canvas: &super::canvas::Canvas) -> (i32, i32) {
        let key = canvas.scale.to_bits();
        if let Some((dpi, w, h)) = self.size.get() {
            if dpi == key {
                return (w, h);
            }
        }
        let (w, h) = bubble_text(canvas, &self.text, 235, CHAT_FONT);
        let size = ((w + 28).clamp(44, 263), (h + 14).max(41));
        self.size.set(Some((key, size.0, size.1)));
        size
    }
}
pub struct Convo {
    pub draft: super::host_chat::Draft,
    pub entries: VecDeque<Entry>,
    pub open: bool,
    pub popup: Popup,
    pub together: bool,
    pub typing: bool,
    pub fullscreen: bool,
    pub relative: bool,
    pub scroll: i32,
    pub unread: u32,
}
impl Default for Convo {
    fn default() -> Self {
        Self {
            draft: Default::default(),
            entries: VecDeque::with_capacity(4),
            open: false,
            popup: Popup::Chat,
            together: false,
            typing: false,
            fullscreen: true,
            relative: true,
            scroll: 0,
            unread: 0,
        }
    }
}
impl Convo {
    pub fn quick(&self) -> bool {
        self.open && (self.together || self.popup == Popup::Quick)
    }
    pub fn chatting(&self) -> bool {
        self.open && self.popup == Popup::Chat
    }
    pub fn push(&mut self, s: String, from_me: bool) {
        if self.entries.len() >= 120 {
            self.entries.pop_front();
        }
        let now = unsafe {
            let mut t = Default::default();
            windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t);
            t
        };
        if !from_me && (!self.chatting() || self.scroll > 0) {
            self.unread = self.unread.saturating_add(1);
        }
        self.entries.push_back(Entry {
            size: Default::default(),
            from_me,
            text: s,
            time: format!("{:02}:{:02}", now.wHour, now.wMinute),
        });
        if from_me {
            self.scroll = 0;
            self.unread = 0;
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Starting,
    Online,
    Offline,
    Waiting,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Ringing,
    Calling,
    Running,
    Ending,
}
pub struct Session {
    pub link: Handle,
    pub phase: Phase,
    pub metrics: Metrics,
    pub access: Access,
    pub since: Instant,
}
impl Session {
    pub fn active(&self) -> bool {
        self.phase == Phase::Running
    }
}
#[derive(Clone, PartialEq)]
pub enum Modal {
    Rename,
    Connect(Device),
    Network(Device),
    LanIncoming,
    ConfirmTrust(Device),
    ConfirmForget(connect_link::Member),
    Members,
    NodeSettings,
    ConfirmNodeUpgrade(SignedUpdate),
    Share(Device),
    Switch(Device, bool),
    Pads,
    TestAudio,
    Credits,
    Exit,
    Upgrade,
    Downloading,
}
#[derive(Default)]
pub struct UpdateState {
    pub offered: Option<SignedUpdate>,
    pub staged: Option<Staged>,
    pub progress: Option<u8>,
    pub dismissed: Option<u64>,
    pub failure: Option<crate::install::UpdateFailure>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LogState {
    #[default]
    Empty,
    Ready,
    Sending,
    Sent,
}
pub struct View {
    pub logs: LogState,
    pub logs_after: Option<Instant>,
    pub scan: u64,
    pub width: i32,
    pub height: i32,
    pub tab: usize,
    pub offset: i32,
    pub ping: Option<u32>,
    pub connectivity: Option<(bool, bool, bool)>,
    pub delays: std::collections::BTreeMap<Id, Option<(crate::net::Route, u32)>>,
    pub mesh: std::collections::BTreeMap<Id, crate::lan::Stage>,
    pub network: &'static str,
    pub nearby: bool,
    pub finding: Option<&'static str>,
    pub me: Device,
    pub(super) theme: super::theme::Theme,
    pub prefs: Prefs,
    pub first: bool,
    pub page: Page,
    pub status: Status,
    pub roster: Roster,
    pub(super) policy: super::policy::Editor,
    pub path: Option<PathBuf>,
    pub modal: Option<Modal>,
    pub local_access: Access,
    pub tunnel: Option<crate::lan::Network>,
    pub session: Option<Session>,
    pub chat: Convo,
    pub page_no: usize,
    pub note: String,
    pub update: UpdateState,
    pub node_offer: Option<SignedUpdate>,
    pub flip: bool,
    pub device: Option<String>,
    pub audio_testing: bool,
    pub driver: bool,
    pub pads: [Option<PadState>; 4],
    pub gpu: String,
    pub mode: String,
}
impl View {
    pub fn new(prefs: Prefs, id: Id) -> Self {
        let first = prefs.name.is_empty();
        let path = if first {
            install::default_path()
        } else {
            install::data_path().ok().flatten()
        };
        let device = None;
        let flip = false;

        let local_access = prefs.access;
        Self {
            logs: LogState::Empty,
            logs_after: None,
            scan: 0,
            width: W,
            height: H,
            tab: 0,
            offset: 0,
            ping: None,
            connectivity: None,
            delays: Default::default(),
            mesh: Default::default(),
            network: "正在选择网络",
            nearby: false,
            finding: None,
            me: prefs.device(id),
            theme: super::theme::Theme::new(prefs.dark),
            prefs,
            first,
            page: Page::Home,
            status: Status::Starting,
            roster: Default::default(),
            policy: Default::default(),
            path,
            modal: None,
            local_access,
            session: None,
            chat: Default::default(),
            page_no: 0,
            note: String::new(),
            update: Default::default(),
            node_offer: None,
            tunnel: None,
            flip,
            device,
            audio_testing: false,
            driver: false,
            pads: Default::default(),
            gpu: String::new(),
            mode: String::new(),
        }
    }
    pub fn section(&self) -> usize {
        self.tab.min(SECTIONS.len() - 1)
    }
    pub fn content(&self) -> i32 {
        SECTIONS[self.section()].0 + 72
    }
    pub fn limit(&self) -> i32 {
        (self.content() + START - self.height).max(0)
    }
    pub fn show_tab(&mut self, j: usize) {
        if j < SECTIONS.len() {
            self.tab = j;
            self.offset = 0;
        }
    }
    pub fn capacity(&self) -> usize {
        ((self.height - 196) / 80).clamp(3, 5) as usize - 2
    }
    pub fn ip(&self, id: Id) -> Option<std::net::Ipv4Addr> {
        self.roster.address(crate::net::owner(), id)
    }
    // The node, not a locally counted page of devices, owns the mode and
    // selected pairs. None keeps the legacy and small-group interaction.
    pub(super) fn pair_choice(&self, id: Id) -> Option<bool> {
        let selected = self.roster.background.as_ref()?;
        (self.prefs.auto_lan
            && self.status == Status::Online
            && self.roster.allowed
            && self.tunnel.is_none()
            && self.roster.peers.iter().any(|p| p.id == id))
        .then(|| !selected.contains(&id))
    }
    pub(super) fn apply_roster(&mut self, roster: Roster) {
        let current = |id: &Id| {
            roster.allowed
                && roster.wants(*id)
                && roster.peers.iter().any(|p| p.id == *id)
                && roster.leases.get(id) == self.roster.leases.get(id)
                && roster.leases.get(&self.me.id) == self.roster.leases.get(&self.me.id)
        };
        self.delays.retain(|id, _| current(id));
        self.mesh.retain(|id, _| self.prefs.auto_lan && current(id));
        self.status = if roster.allowed {
            Status::Online
        } else {
            Status::Waiting
        };
        self.roster = roster;
    }
    fn tracks(&self, id: Id) -> bool {
        self.roster.allowed && self.roster.wants(id) && self.roster.peers.iter().any(|p| p.id == id)
    }
    pub(super) fn peer_rtt(&mut self, id: Id, rtt: Option<(crate::net::Route, u32)>) {
        if self.tracks(id) {
            self.delays.insert(id, rtt);
        } else {
            self.delays.remove(&id);
        }
    }
    pub(super) fn mesh_stage(&mut self, id: Id, stage: Option<crate::lan::Stage>) {
        if let Some(stage) = stage.filter(|_| self.prefs.auto_lan && self.tracks(id)) {
            self.mesh.insert(id, stage);
        } else {
            self.mesh.remove(&id);
        }
    }
    pub fn active(&self) -> bool {
        self.session.as_ref().is_some_and(Session::active)
    }
    pub fn linked(&self) -> bool {
        self.mesh
            .values()
            .any(|m| matches!(m, crate::lan::Stage::Adapter | crate::lan::Stage::Up(..)))
    }
    pub fn lan_stage(&self, id: Id) -> Option<crate::lan::Stage> {
        self.tunnel
            .as_ref()
            .filter(|t| t.link.device.id == id)
            .map(|t| t.stage)
            .or_else(|| self.mesh.get(&id).copied())
    }
    pub fn latency(&self, id: Id) -> Option<(crate::net::Route, u32)> {
        use crate::lan::Stage;
        if let Some(s) = self.session.as_ref().filter(|s| {
            s.active() && s.link.peer.id == id && s.metrics.route != crate::net::Route::Probing
        }) {
            return Some((s.metrics.route, s.metrics.rtt));
        }
        if let Some(Stage::Up(route, rtt)) = self.lan_stage(id) {
            return Some((route, rtt));
        }
        self.delays.get(&id).copied().flatten()
    }
    pub fn lan_active(&self) -> bool {
        self.tunnel.is_some() || self.linked()
    }
    pub fn admin(&self) -> bool {
        self.status == Status::Online && self.roster.allowed && self.roster.admin
    }
    pub fn can_upload(&self) -> bool {
        crate::rules::log_upload_allowed(
            self.status == Status::Online,
            self.roster.allowed && reports_allowed(&self.roster),
            self.logs == LogState::Ready && self.path.is_some(),
            !self.first && !self.busy() && !self.prefs.no_logs,
        )
    }
    pub fn busy(&self) -> bool {
        self.tunnel.is_some()
            || self.session.is_some()
            || self.update.progress.is_some()
            || self.audio_testing
    }
    pub fn host(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.link.hosting)
    }
    pub fn issue(&self, a: Action) -> bool {
        self.session.as_ref().is_some_and(|s| s.link.issue(a))
    }
    pub fn peer(&self, id: Id) -> Option<Device> {
        self.roster.peers.iter().find(|p| p.id == id).cloned()
    }
    pub fn dialog(&self) -> bool {
        self.modal.is_some()
            || self
                .session
                .as_ref()
                .is_some_and(|s| s.phase == Phase::Ringing)
    }
    pub fn destination(&self) -> Option<&std::path::Path> {
        self.path.as_deref()
    }
    pub fn lock(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|s| s.phase == Phase::Calling || s.phase == Phase::Ending)
    }
}
pub fn badge(id: Id) -> String {
    let parts = hex::encode_upper(&id.as_bytes()[..5]);
    format!("{}-{}", &parts[..5], &parts[5..])
}
