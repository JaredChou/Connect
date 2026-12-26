//! SDL owns physical readers on the viewing side. Only the sharing side
//! creates virtual targets. A virtual controller is never a local input source.
mod dualsense;
use crate::{
    haptics::{Feedback, Mixer, Mode, Pulse, Seat, Selector, Settings},
    model::{Pad, Rumble},
    rules,
};
#[cfg(test)]
use anyhow::bail;
use anyhow::{Context, Result, ensure};
use sdl3_sys::everything::*;
use std::{
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU16, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use vigem_client::{
    Client, TargetId, XButtons, XGamepad, XRequestNotification, XTarget, Xbox360Wired,
};
use windows_sys::Win32::UI::Input::XboxController::{XINPUT_STATE, XInputGetState};

static VIRTUAL: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
pub fn virtual_slots() -> u8 {
    VIRTUAL.load(Ordering::Acquire)
}
static EXCLUSIVE: std::sync::Mutex<()> = std::sync::Mutex::new(());
pub fn occupied() -> u8 {
    let mut mask = 0;
    for i in 0..4 {
        let mut s = XINPUT_STATE::default();
        if unsafe { XInputGetState(i, &mut s) } == 0 {
            mask |= 1 << i;
        }
    }
    mask
}
pub fn available() -> bool {
    Client::connect().is_ok()
}
struct Target {
    slot: u8,
    device: XTarget,
    feedback: Option<Pin<Box<XRequestNotification>>>,
    last: Pad,
}
impl Target {
    fn open(reserved: u8) -> Result<Self> {
        let taken = reserved | occupied();
        ensure!(taken & 15 != 15, "手柄位置已满，保留主机现有手柄");
        let client = Client::connect().context("主机缺少 ViGEmBus 手柄驱动")?;
        let mut device = Xbox360Wired::new(client, TargetId::XBOX360_WIRED);
        device.plugin().context("手柄创建失败")?;
        device.wait_ready().context("手柄没有就绪")?;
        // ViGEmClient #31: get_user_index can always report zero. Instead
        // observe a single stable addition in XInput. Reports and feedback
        // always address this exact target handle, never the numeric index.
        let mut assigned = None;
        for _ in 0..100 {
            let active = occupied();
            let added = active & !taken;
            if added.count_ones() == 1 && active & taken == taken {
                let index = added.trailing_zeros();
                thread::sleep(Duration::from_millis(45));
                if rules::slot_allowed(taken, index) && occupied() == active {
                    assigned = Some(index as u8);
                    break;
                }
            }
            thread::sleep(Duration::from_millis(15));
        }
        let slot = assigned.context("系统未能分配独立手柄，已保留原有手柄")?;
        // A newly plugged ViGEm target may have non-neutral initial axes.
        // Send the neutral state before deduplicating the first real report.
        device
            .update(&XGamepad::default())
            .context("手柄初始状态写入失败")?;
        let mut initial = XINPUT_STATE::default();
        if unsafe { XInputGetState(u32::from(slot), &mut initial) } == 0 {
            let g = initial.Gamepad;
            if g.sThumbLX != 0
                || g.sThumbLY != 0
                || g.sThumbRX != 0
                || g.sThumbRY != 0
                || g.wButtons != 0
                || g.bLeftTrigger != 0
                || g.bRightTrigger != 0
            {
                // On some ViGEm versions an all-zero report is deduplicated
                // while Windows still caches the device's startup state.
                // Prime one least significant axis bit, no buttons/triggers.
                device.update(&XGamepad {
                    thumb_lx: 1,
                    ..Default::default()
                })?;
                device.update(&XGamepad::default())?;
            }
        }
        let mut feedback = device.request_notification().ok().map(Box::pin);
        if let Some(req) = &mut feedback {
            req.as_mut().request();
        }
        VIRTUAL.fetch_or(1 << slot, Ordering::Release);
        Ok(Self {
            slot,
            device,
            feedback,
            last: Pad::default(),
        })
    }
    fn set(&mut self, state: Pad) -> Result<()> {
        if self.last == state {
            return Ok(());
        }
        let [thumb_lx, thumb_ly, thumb_rx, thumb_ry] = state.axes;
        self.device.update(&XGamepad {
            buttons: XButtons(state.buttons & 0xf7ff),
            left_trigger: state.triggers[0],
            right_trigger: state.triggers[1],
            thumb_lx,
            thumb_ly,
            thumb_rx,
            thumb_ry,
        })?;
        self.last = state;
        Ok(())
    }
    fn poll(&mut self, index: u8) -> Option<Rumble> {
        let req = self.feedback.as_mut()?;
        let buf = match req.as_mut().poll(false) {
            Ok(Some(b)) => b,
            Ok(None) => return None,
            Err(_) => {
                self.feedback = None;
                return None;
            }
        };
        req.as_mut().request();
        Some(Rumble {
            index,
            large: buf.large_motor,
            small: buf.small_motor,
        })
    }
}
impl Drop for Target {
    fn drop(&mut self) {
        let _ = self.set(Pad::default());
        let _ = self.device.unplug();
        self.feedback.take();
        VIRTUAL.fetch_and(!(1 << self.slot), Ordering::Release);
    }
}
struct Reader {
    ptr: *mut SDL_Gamepad,
    xbox: Option<u32>,
    id: u32,
    grip: bool,
    triggers: bool,
    sony: bool,
    linear: bool,
    triggering: bool,
    gripping: bool,
    mix: Mixer,
}
impl Reader {
    // Only SDL's own Windows XInput driver names a slot this way. Neither
    // order of discovery, SDL player index nor the product ID identifies a
    // specific device when two controllers have the same model.
    fn xbox_slot(path: &str) -> Option<u32> {
        match path.strip_prefix("XInput#")?.as_bytes() {
            [n @ b'0'..=b'3'] => Some(u32::from(*n - b'0')),
            _ => None,
        }
    }
    fn open(ptr: *mut SDL_Gamepad, id: u32) -> Self {
        unsafe {
            let path = SDL_GetGamepadPath(ptr);
            let xbox = if path.is_null() {
                None
            } else {
                std::ffi::CStr::from_ptr(path)
                    .to_str()
                    .ok()
                    .and_then(Self::xbox_slot)
            };
            let props = SDL_GetGamepadProperties(ptr);
            let grip = SDL_GetBooleanProperty(props, SDL_PROP_GAMEPAD_CAP_RUMBLE_BOOLEAN, false);
            let triggers =
                SDL_GetBooleanProperty(props, SDL_PROP_GAMEPAD_CAP_TRIGGER_RUMBLE_BOOLEAN, false);
            let period = if SDL_GetGamepadConnectionState(ptr) == SDL_JOYSTICK_CONNECTION_WIRELESS {
                10
            } else {
                5
            };
            let id_pair = (SDL_GetGamepadVendor(ptr), SDL_GetGamepadProduct(ptr));
            let sony = matches!(id_pair, (0x054c, 0x0ce6 | 0x0df2))
                && SDL_GetGamepadType(ptr) == SDL_GAMEPAD_TYPE_PS5;
            let apex = id_pair == (0x37d7, 0x2502);
            let linear = apex || sony;
            let triggers = sony || (triggers && apex);
            Self {
                ptr,
                xbox,
                id,
                grip,
                triggers,
                sony,
                linear,
                triggering: false,
                gripping: false,
                mix: Mixer::new(period),
            }
        }
    }
    fn wants_trigger(&self) -> bool {
        self.triggers || self.sony
    }
    fn route(&self, mut effect: Feedback) -> Feedback {
        if effect.official && !self.triggers {
            let [l, r, a, b] = effect.pulse.0;
            // Only genuine DualSense / DualSense Edge receive an approximation.
            // Never mix trigger strength into an unidentified or rotor pad.
            effect.pulse = if self.sony {
                Pulse([l.max(a / 2), r.max(b / 2), 0, 0])
            } else {
                Pulse([l, r, 0, 0])
            };
        }
        effect
    }
    fn actuate(&mut self, pulse: Pulse) -> bool {
        let [l, r, a, b] = pulse.0.map(|v| u16::from(v) * 257);
        let start = Instant::now();
        let mut delivered = true;
        unsafe {
            if self.grip && (self.gripping || l != 0 || r != 0) {
                let active = l != 0 || r != 0;
                // SDL keeps the watchdog tied to this exact device handle.
                if SDL_RumbleGamepad(self.ptr, l, r, if active { 125 } else { 0 }) {
                    self.gripping = active;
                } else {
                    delivered = false;
                }
            } else if !self.grip && (l != 0 || r != 0) {
                delivered = false;
            }
            if self.triggers && (self.triggering || a != 0 || b != 0) {
                let success = if self.sony && a == 0 && b == 0 {
                    dualsense::release(self.ptr)
                } else if self.sony {
                    dualsense::send(self.ptr, pulse.0[2], pulse.0[3])
                } else {
                    SDL_RumbleGamepadTriggers(self.ptr, a, b, 125)
                };
                if success {
                    self.triggering = a != 0 || b != 0;
                } else {
                    self.triggers = false;
                    if self.sony && (a != 0 || b != 0) {
                        self.triggering = !dualsense::release(self.ptr);
                        if self.grip && !self.triggering {
                            self.gripping =
                                SDL_RumbleGamepad(self.ptr, l.max(a / 2), r.max(b / 2), 125);
                        }
                    }
                }
            }
        }
        self.mix.cost(start.elapsed());
        delivered
    }
    fn state(&self) -> Pad {
        unsafe {
            if let Some(slot) = self.xbox {
                // Read both sticks and both independent triggers in one
                // report, even before the first button press. The returned
                // axes are already in the host's XInput coordinate system.
                let mut value = XINPUT_STATE::default();
                if XInputGetState(slot, &mut value) != 0 {
                    return Pad::default();
                }
                let g = value.Gamepad;
                return Pad {
                    buttons: g.wButtons & 0xf7ff,
                    triggers: [g.bLeftTrigger, g.bRightTrigger],
                    axes: [g.sThumbLX, g.sThumbLY, g.sThumbRX, g.sThumbRY],
                };
            }
            // SDL face buttons use physical positions for Xbox, Nintendo and PlayStation.
            let map = [
                0x1000, 0x2000, 0x4000, 0x8000, 0x20, 0x400, 0x10, 0x40, 0x80, 0x100, 0x200, 1, 2,
                4, 8,
            ];
            let mut buttons = 0;
            for (i, mask) in map.into_iter().enumerate() {
                if SDL_GetGamepadButton(self.ptr, SDL_GamepadButton(i as i32)) {
                    buttons |= mask
                }
            }
            let axis = |i| SDL_GetGamepadAxis(self.ptr, SDL_GamepadAxis(i));
            let trigger = |v: i16| ((v.max(0) as u32 * 255 + 16383) / 32767) as u8;
            Pad {
                buttons,
                triggers: [trigger(axis(4)), trigger(axis(5))],
                axes: [
                    axis(0),
                    axis(1).saturating_neg(),
                    axis(2),
                    axis(3).saturating_neg(),
                ],
            }
        }
    }
    fn rumble(&self, r: Rumble) {
        unsafe {
            SDL_RumbleGamepad(self.ptr, r.large as u16 * 257, r.small as u16 * 257, 350);
        }
    }
}
impl Drop for Reader {
    fn drop(&mut self) {
        unsafe {
            if self.gripping {
                SDL_RumbleGamepad(self.ptr, 0, 0, 0);
            }
            if self.triggering {
                if self.sony {
                    dualsense::release(self.ptr);
                } else if self.triggers {
                    SDL_RumbleGamepadTriggers(self.ptr, 0, 0, 0);
                }
            }
            SDL_CloseGamepad(self.ptr);
        }
    }
}
struct Physical([Option<Reader>; 4]);
impl Physical {
    fn open() -> Result<Self> {
        unsafe {
            // Keep Xbox input and output on the same native XInput handle.
            // RawInput tries to infer the output pad from button transitions.
            // Leave HIDAPI enabled for Sony and vendor-specific controllers.
            SDL_SetHint(c"SDL_JOYSTICK_RAWINPUT".as_ptr(), c"0".as_ptr());
            SDL_SetHint(c"SDL_XINPUT_ENABLED".as_ptr(), c"1".as_ptr());
            SDL_SetHint(
                c"SDL_JOYSTICK_ALLOW_BACKGROUND_EVENTS".as_ptr(),
                c"1".as_ptr(),
            );
            ensure!(SDL_InitSubSystem(SDL_INIT_GAMEPAD), "手柄读取初始化失败");
            SDL_SetGamepadEventsEnabled(false);
            SDL_SetJoystickEventsEnabled(false);
        }
        Ok(Self(Default::default()))
    }
    fn update(&mut self, discover: bool) {
        unsafe {
            SDL_UpdateGamepads();
            for entry in &mut self.0 {
                if entry
                    .as_ref()
                    .is_some_and(|pad| !SDL_GamepadConnected(pad.ptr))
                {
                    *entry = None;
                }
            }
            if !discover {
                return;
            }
            let mut count = 0;
            let ids = SDL_GetGamepads(&mut count);
            if ids.is_null() {
                return;
            }
            for i in 0..count.min(32) {
                let id = *ids.add(i as usize);
                if self.0.iter().flatten().any(|r| r.id == id.0) {
                    continue;
                }
                let Some(entry) = self.0.iter_mut().find(|s| s.is_none()) else {
                    break;
                };
                let ptr = SDL_OpenGamepad(id);
                if !ptr.is_null() {
                    *entry = Some(Reader::open(ptr, id.0));
                }
            }
            SDL_free(ids.cast());
        }
    }
}
impl Drop for Physical {
    fn drop(&mut self) {
        self.0 = Default::default();
        unsafe {
            SDL_QuitSubSystem(SDL_INIT_GAMEPAD);
        }
    }
}
#[derive(Debug, Clone, Copy)]
pub enum Packet {
    State(u8, u32, Option<Pad>),
    Rumble(u32, Rumble, Instant),
    Effect(Feedback, Instant, Duration),
    Trial(Feedback, Instant, Duration),
    Configure(Settings, bool),
    Selected(Option<Seat>),
    Count(u8),
    Error(&'static str),
}
// One coarse bit per stage. No values, hardware IDs, or input history.
pub(crate) mod health {
    pub const SEEN: u16 = 1;
    pub const FOCUSED: u16 = 2;
    pub const STANDARD: u16 = 4;
    pub const AUTO: u16 = 8;
    pub const CAPABLE: u16 = 16;
    pub const XINPUT: u16 = 32;
    pub const RX_GAME: u16 = 64;
    pub const RX_EFFECT: u16 = 128;
    pub const ACCEPTED: u16 = 256;
    pub const WRITTEN: u16 = 512;
    pub const FAILED: u16 = 1024;
    pub const LATE: u16 = 2048;
    pub const UNMATCHED: u16 = 4096;
    pub const MASK: u16 = 8191;
    pub fn label(flags: u16) -> Option<&'static str> {
        if flags & SEEN == 0 {
            return None;
        }
        Some(if flags & FOCUSED == 0 {
            "客机控制已暂停"
        } else if flags & (STANDARD | AUTO) == 0 {
            "客机已关闭震动"
        } else if flags & CAPABLE == 0 {
            "手柄未开放震动"
        } else if flags & FAILED != 0 {
            "震动输出失败"
        } else if flags & UNMATCHED != 0 && flags & WRITTEN == 0 {
            "手柄等待匹配"
        } else if flags & WRITTEN != 0 {
            "震动已提交"
        } else if flags & XINPUT != 0 {
            "Xbox 已就绪"
        } else {
            "手柄已就绪"
        })
    }
}
pub struct Worker {
    tx: crossbeam_channel::Sender<Packet>,
    health: Arc<AtomicU16>,
    active: Arc<AtomicBool>,
    focused: Arc<AtomicBool>,
    pub rx: mpsc::Receiver<Packet>,
    handle: Option<thread::JoinHandle<()>>,
}
// The standalone motor test remains independent of any network code.
pub(crate) type StateSink = Box<dyn Fn(u8, u32, Option<Pad>) -> bool + Send>;
impl Worker {
    #[cfg(test)]
    pub fn simulated() -> (
        Self,
        mpsc::Sender<Packet>,
        crossbeam_channel::Receiver<Packet>,
    ) {
        let (tx, received) = crossbeam_channel::bounded(4096);
        let (send, rx) = mpsc::channel(512);
        (
            Self {
                tx,
                rx,
                health: Arc::new(AtomicU16::new(health::SEEN | health::CAPABLE)),
                active: Arc::new(AtomicBool::new(true)),
                focused: Arc::new(AtomicBool::new(true)),
                handle: None,
            },
            send,
            received,
        )
    }
    pub fn start(host: bool, settings: Settings, sound: bool) -> Result<Self> {
        Self::start_with_sink(host, settings, sound, None)
    }
    pub(crate) fn start_with_sink(
        host: bool,
        settings: Settings,
        sound: bool,
        sink: Option<StateSink>,
    ) -> Result<Self> {
        let (tx, input) = crossbeam_channel::bounded(64);
        let (output, rx) = mpsc::channel(96);
        let health = Arc::new(AtomicU16::new(0));
        let flags = health.clone();
        let active = Arc::new(AtomicBool::new(true));
        let on = active.clone();
        let focused = Arc::new(AtomicBool::new(false));
        let allowed = focused.clone();
        let handle = thread::Builder::new()
            .name("Connect gamepad".into())
            .spawn(move || {
                let _lock = EXCLUSIVE.lock().unwrap_or_else(|e| e.into_inner());
                if !on.load(Ordering::Acquire) {
                    return;
                }
                if host {
                    emulate(on, allowed, input, output);
                } else {
                    read(on, allowed, input, output, settings, sound, flags, sink);
                }
            })?;
        Ok(Self {
            health,
            tx,
            active,
            focused,
            rx,
            handle: Some(handle),
        })
    }
    pub fn submit(&self, p: Packet) {
        if self.tx.try_send(p).is_err() && matches!(p, Packet::Configure(..)) {
            self.focus(false);
            self.active.store(false, Ordering::Release);
        }
    }
    pub fn focus(&self, yes: bool) {
        self.focused.store(yes, Ordering::Release)
    }
    pub fn take_health(&self) -> u16 {
        self.health.swap(0, Ordering::Relaxed)
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
        self.focus(false);
        // Each worker is mutually exclusive; keep PnP off the network thread.
        if let Some(handle) = self.handle.take() {
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                let _ = thread::Builder::new()
                    .name("Connect unplug".into())
                    .spawn(move || {
                        let _ = handle.join();
                    });
            }
        }
    }
}
fn read(
    on: Arc<AtomicBool>,
    allowed: Arc<AtomicBool>,
    input: crossbeam_channel::Receiver<Packet>,
    out: mpsc::Sender<Packet>,
    mut settings: Settings,
    mut sound: bool,
    health: Arc<AtomicU16>,
    sink: Option<StateSink>,
) {
    let Ok(mut pads) = Physical::open() else {
        let _ = out.try_send(Packet::Error("无法读取本机手柄"));
        return;
    };
    let mut last: [Option<Pad>; 4] = [None; 4];
    let mut generation = [0u32; 4];
    let mut refresh = Instant::now();
    let mut scan = Instant::now();
    let mut testing = [None::<(u32, Instant)>; 4];
    let mut count = 0;
    let mut selection = Selector::default();
    let mut requested = None;
    let mut pending = None;
    let mut active_until = Instant::now();
    let mut was_focused = false;
    while on.load(Ordering::Acquire) {
        let now = Instant::now();
        let discover = now >= scan;
        if discover {
            scan = now + Duration::from_millis(500);
        }
        pads.update(discover);
        let focused = allowed.load(Ordering::Acquire);
        let heartbeat = now >= refresh || focused != was_focused;
        was_focused = focused;
        if heartbeat {
            refresh = now + Duration::from_millis(80);
        }
        let n = pads.0.iter().flatten().count() as u8;
        if n != count {
            count = n;
            let _ = out.try_send(Packet::Count(count));
        }
        let mut candidates = [None; 4];
        let mut flags = 0u16;
        for (i, entry) in pads.0.iter().enumerate() {
            let state = entry
                .as_ref()
                .map(|r| if focused { r.state() } else { Pad::default() });
            let token = entry.as_ref().map_or(0, |r| r.id);
            if focused && last[i] != state {
                active_until = now + Duration::from_millis(220);
            }
            if (heartbeat || last[i] != state || generation[i] != token)
                && match sink.as_ref() {
                    Some(send) => send(i as u8, token, state),
                    None => out.try_send(Packet::State(i as u8, token, state)).is_ok(),
                }
            {
                last[i] = state;
                generation[i] = token;
            }
            if let (Some(d), Some(s)) = (entry, state) {
                flags |= health::SEEN;
                if d.xbox.is_some() {
                    flags |= health::XINPUT;
                }
                if d.grip || d.triggers {
                    flags |= health::CAPABLE;
                }
                if (d.grip || d.triggers) && generation[i] == token {
                    let pressed = s.buttons != 0
                        || s.triggers.iter().any(|v| *v > 50)
                        || s.axes.iter().any(|v| v.unsigned_abs() > 10500);
                    candidates[i] = Some((
                        Seat {
                            index: i as u8,
                            id: d.id,
                            period: d.mix.period(),
                            trigger: d.wants_trigger(),
                        },
                        pressed,
                    ));
                }
            }
        }
        let seat = selection.choose(candidates);
        for cmd in pending.take().into_iter().chain(input.try_iter().take(64)) {
            match cmd {
                Packet::Configure(s, enabled) => {
                    for pad in pads.0.iter_mut().flatten() {
                        pad.mix.cancel();
                    }
                    testing.fill(None);
                    settings = s;
                    sound = enabled;
                }
                Packet::Trial(f, at, delay) => {
                    let i = f.index as usize;
                    let Some(Some(pad)) = pads.0.get_mut(i) else {
                        continue;
                    };
                    if !rules::motor_allowed(on.load(Ordering::Acquire), focused, f.token, pad.id)
                        || !f.official
                        || settings.mode != Mode::Auto
                        || !sound
                        || at.elapsed() > Duration::from_millis(50)
                    {
                        continue;
                    }
                    testing[i] = Some((pad.id, at + Duration::from_millis(170)));
                    pad.mix
                        .schedule(pad.route(f), at, delay, settings.drive.rotor(pad.linear));
                }
                Packet::Effect(f, at, delay) => {
                    let Some(Some(pad)) = pads.0.get_mut(f.index as usize) else {
                        continue;
                    };
                    if !rules::motor_allowed(on.load(Ordering::Acquire), focused, f.token, pad.id)
                        || settings.mode == Mode::Off
                    {
                        continue;
                    }
                    if f.official
                        && (settings.mode != Mode::Auto
                            || !sound
                            || !seat.is_some_and(|s| s.id == pad.id))
                    {
                        continue;
                    }
                    pad.mix
                        .schedule(pad.route(f), at, delay, settings.drive.rotor(pad.linear));
                }
                _ => {}
            }
        }
        let enhance = focused && sound && settings.mode == Mode::Auto;
        let next = seat.filter(|_| enhance);
        if next != requested && out.try_send(Packet::Selected(next)).is_ok() {
            requested = next;
        }
        let mut delay = Duration::from_millis(if count == 0 || !focused {
            32
        } else if now < active_until {
            1
        } else if sink.is_some() {
            2
        } else {
            4
        });
        let poll_delay = delay;
        for (i, entry) in pads.0.iter_mut().enumerate() {
            let Some(p) = entry else {
                testing[i] = None;
                continue;
            };
            if !focused {
                testing[i] = None;
            }
            let enabled = focused && allowed.load(Ordering::Acquire) && settings.mode != Mode::Off;
            let current = Instant::now();
            let selected = next.is_some_and(|s| s.id == p.id)
                || enhance
                    && testing[i].is_some_and(|(token, until)| token == p.id && current < until);
            if let Some(wait) = p.mix.drain(
                current,
                enabled,
                selected,
                p.triggers,
                settings.drive.rotor(p.linear),
                settings.strength,
            ) {
                delay = delay.min(wait);
            }
            if let Some(output) = p.mix.next(current, enabled, selected) {
                if !p.actuate(output) {
                    flags |= health::FAILED;
                    p.mix.failed(current);
                } else if !output.is_zero() {
                    flags |= health::WRITTEN;
                }
            }
        }
        if flags != 0 && health.load(Ordering::Relaxed) & flags != flags {
            health.fetch_or(flags, Ordering::Relaxed);
        }
        if sink.is_some() && count != 0 && focused {
            // Poll relative to the last sample. Device discovery and motor
            // output must not add their whole duration to the next interval.
            delay = delay.min(
                poll_delay
                    .saturating_sub(now.elapsed())
                    .max(Duration::from_micros(200)),
            );
        }
        pending = input.recv_timeout(delay).ok();
    }
}
fn emulate(
    on: Arc<AtomicBool>,
    allowed: Arc<AtomicBool>,
    input: crossbeam_channel::Receiver<Packet>,
    out: mpsc::Sender<Packet>,
) {
    let mut devices: [Option<Target>; 4] = Default::default();
    let mut gen_id = [0u32; 4];
    let mut seen = [Instant::now(); 4];
    let mut motors = [Rumble::default(); 4];
    let mut refresh = seen;
    let mut retry = seen;
    let mut active = 0;
    let mut warned = false;
    while on.load(Ordering::Acquire) {
        let delay = if active == 0 { 30 } else { 4 };
        if let Ok(Packet::State(index, token, state)) =
            input.recv_timeout(Duration::from_millis(delay))
        {
            let i = index as usize;
            if i >= 4 {
                continue;
            }
            if gen_id[i] != token {
                devices[i] = None;
                gen_id[i] = token;
                motors[i] = Rumble::default();
                retry[i] = Instant::now();
            }
            seen[i] = Instant::now();
            if let Some(state) = state {
                if devices[i].is_none() && seen[i] >= retry[i] {
                    let taken = devices.iter().flatten().fold(0u8, |a, d| a | (1 << d.slot));
                    match Target::open(taken) {
                        Ok(t) => {
                            devices[i] = Some(t);
                            warned = false;
                        }
                        Err(_) => {
                            retry[i] = Instant::now() + Duration::from_secs(4);
                            if !warned {
                                let issue = if !available() {
                                    "主机缺少 ViGEmBus 驱动，无法接入客机手柄"
                                } else if occupied() == 15 {
                                    "四个手柄位置已满，主机手柄不会被替换"
                                } else {
                                    "未能获得独立手柄位置，已保留原有手柄"
                                };
                                let _ = out.try_send(Packet::Error(issue));
                                warned = true;
                            }
                        }
                    }
                }
                if let Some(t) = &mut devices[i] {
                    let enabled = allowed.load(Ordering::Acquire) && on.load(Ordering::Acquire);
                    if t.set(if enabled { state } else { Pad::default() }).is_err() {
                        devices[i] = None;
                    }
                }
            } else {
                devices[i] = None;
            }
        }
        for (i, entry) in devices.iter_mut().enumerate() {
            if seen[i].elapsed() > Duration::from_secs(3) {
                *entry = None;
                motors[i] = Rumble::default();
                continue;
            }
            if let Some(t) = entry {
                if !allowed.load(Ordering::Acquire)
                    || seen[i].elapsed() > Duration::from_millis(350)
                {
                    let _ = t.set(Pad::default());
                }
                let event = t.poll(i as u8);
                if let Some(r) = event {
                    motors[i] = r;
                }
                let motor = motors[i];
                if event.is_some()
                    || ((motor.large != 0 || motor.small != 0) && Instant::now() >= refresh[i])
                {
                    if allowed.load(Ordering::Acquire)
                        && seen[i].elapsed() < Duration::from_millis(350)
                    {
                        let _ = out.try_send(Packet::Rumble(gen_id[i], motor, Instant::now()));
                    } else {
                        motors[i] = Rumble::default();
                    }
                    refresh[i] = Instant::now() + Duration::from_millis(44);
                }
            }
        }
        let n = devices.iter().flatten().count() as u8;
        if active != n {
            active = n;
            let _ = out.try_send(Packet::Count(n));
        }
    }
}
#[cfg(test)]
pub(crate) mod apex_trial;
#[cfg(test)]
#[path = "pads/virtual_tests.rs"]
mod virtual_tests;
#[cfg(test)]
mod tests {
    use super::apex_trial::{apex_pair, loop_transport};
    use super::*;
    #[test]
    #[ignore = "Requires an installed ViGEmBus. Exercises only new, neutral test controllers."]
    fn separate_devices() -> Result<()> {
        let before = occupied();
        ensure!(before.count_ones() <= 2, "需要两个空闲位置");
        let local = if before == 0 {
            Some(Target::open(0)?)
        } else {
            None
        };
        let held = before | local.as_ref().map_or(0, |pad| 1 << pad.slot);
        let mut first = Target::open(held)?;
        let mut second = Target::open(held | (1 << first.slot))?;
        let second_slot = second.slot;
        let mask = held | (1 << first.slot) | (1 << second.slot);
        eprintln!(
            "Host mask {held:04b}, guest A {}, guest B {}",
            first.slot + 1,
            second.slot + 1
        );
        assert_eq!(mask.count_ones(), held.count_ones() + 2);
        assert_eq!(occupied(), mask);
        if mask == 15 {
            assert!(Target::open(mask).is_err());
        }
        use windows_sys::Win32::UI::Input::XboxController::{XINPUT_VIBRATION, XInputSetState};
        for (slot, left, right) in [(first.slot, 0x8000, 0x1000), (second.slot, 0x2000, 0xb000)] {
            assert_eq!(before & (1 << slot), 0);
            let v = XINPUT_VIBRATION {
                wLeftMotorSpeed: left,
                wRightMotorSpeed: right,
            };
            assert_eq!(unsafe { XInputSetState(slot as u32, &v) }, 0);
        }
        let mut mot = [None; 2];
        for _ in 0..80 {
            for (i, pad) in [&mut first, &mut second].into_iter().enumerate() {
                if let Some(r) = pad.poll(i as u8) {
                    if r.large != 0 {
                        mot[i] = Some(r);
                    }
                }
            }
            if mot.iter().all(Option::is_some) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        eprintln!("Independent virtual motor feedback {mot:?}");
        assert!(mot[0].is_some_and(|r| r.index == 0 && r.large > r.small));
        assert!(mot[1].is_some_and(|r| r.index == 1 && r.large < r.small));
        drop(first);
        thread::sleep(Duration::from_millis(350));
        let again = Target::open(held | (1 << second.slot))?;
        assert!(held & (1 << again.slot) == 0 && again.slot != second.slot);
        assert_eq!(second.slot, second_slot);
        assert_eq!(
            occupied() & (held | (1 << second.slot)),
            held | (1 << second.slot)
        );
        drop((again, second, local));
        for _ in 0..100 {
            if occupied() == before {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(20));
        }
        bail!("测试手柄未释放");
    }
    #[test]
    #[ignore = "Manual stick isolation, discard all values and report threshold booleans only"]
    fn physical_sticks() -> Result<()> {
        let mut p = Physical::open()?;
        let mut seen = [false; 2];
        let mut movement = [0u8; 2];
        let mut simultaneous = false;
        let mut prev = 0u8;
        let mut order = Vec::new();
        eprintln!("Ready for manual stick check");
        for i in 0..5100 {
            p.update(i % 25 == 0);
            let mut active = 0;
            for d in p.0.iter().flatten() {
                let j = match unsafe { (SDL_GetGamepadVendor(d.ptr), SDL_GetGamepadProduct(d.ptr)) }
                {
                    (0x054c, 0x0ce6) => 0,
                    (0x37d7, 0x2502) => 1,
                    _ => continue,
                };
                seen[j] = true;
                let axes = d.state().axes;
                for a in 0..4 {
                    if axes[a].unsigned_abs() > 18000 {
                        active |= 1 << j;
                        movement[j] |= 1 << a;
                    }
                }
            }
            simultaneous |= active == 3;
            if active != 0 && prev != active {
                if order.len() < 12 {
                    order.push(active);
                }
                prev = active;
            }
            if movement == [15; 2] && active == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(12));
        }
        eprintln!(
            "Present {seen:?}; axes crossed half-scale PS5 {:04b} Flydigi {:04b}; overlap {simultaneous}; order {order:?}",
            movement[0], movement[1]
        );
        ensure!(seen == [true; 2] && movement == [15; 2] && !simultaneous);
        Ok(())
    }
    #[test]
    #[ignore = "Manual physical motor test. Run only with explicit user confirmation"]
    fn physical_motors() -> Result<()> {
        ensure!(
            std::env::var("CONNECT_PHYSICAL_PAD_TEST").as_deref()
                == Ok("PS5-SINGLE-FLYDIGI-DOUBLE"),
            "missing test permission"
        );
        let mut p = Physical::open()?;
        for _ in 0..24 {
            p.update(true);
            thread::sleep(Duration::from_millis(42));
        }
        let find = |v, prod| {
            p.0.iter().flatten().find(|d| unsafe {
                SDL_GetGamepadVendor(d.ptr) == v && SDL_GetGamepadProduct(d.ptr) == prod
            })
        };
        let ps = find(0x054c, 0x0ce6).context("DualSense not present")?;
        let fly = find(0x37d7, 0x2502).context("Flydigi not present")?;
        ensure!(ps.id != fly.id);
        for (d, n) in [(ps, 1), (fly, 2)] {
            for _ in 0..n {
                ensure!(
                    unsafe {
                        SDL_GamepadConnected(d.ptr) && SDL_RumbleGamepad(d.ptr, 19500, 10500, 250)
                    },
                    "rumble failed"
                );
                eprintln!("pulse accepted by SDL controller {}", d.id);
                for _ in 0..16 {
                    unsafe { SDL_UpdateGamepads() };
                    thread::sleep(Duration::from_millis(20));
                }
                unsafe {
                    SDL_RumbleGamepad(d.ptr, 0, 0, 0);
                }
                thread::sleep(Duration::from_millis(280));
            }
            if n == 1 {
                thread::sleep(Duration::from_millis(1650));
            }
        }
        Ok(())
    }
    #[test]
    #[ignore = "Identify the two attached pads, verify routing without energizing either motor"]
    fn grip_only_isolation() -> Result<()> {
        let mut pads = Physical::open()?;
        for _ in 0..8 {
            pads.update(true);
            thread::sleep(Duration::from_millis(36));
        }
        let ids = apex_pair(&pads)?;
        for p in pads.0.iter_mut().flatten() {
            let index = if p.id == ids[0] { 0 } else { 1 };
            ensure!(!p.sony);
            let mut masked = 0;
            for v in 0..=255u8 {
                let f = Feedback {
                    token: p.id,
                    index,
                    official: true,
                    pulse: Pulse([0, 0, v, 255 - v]),
                };
                let event = p.route(f);
                if !p.triggers {
                    ensure!(event.pulse.is_zero());
                    for rotor in [false, true] {
                        let now = Instant::now();
                        p.mix.enhanced(
                            event,
                            now,
                            now,
                            p.triggers,
                            rotor,
                            crate::haptics::Strength::Normal,
                        );
                        ensure!(p.mix.next(now, true, true).is_none());
                    }
                    masked += 1;
                }
                let grip = Feedback {
                    pulse: Pulse([71, 28, v, 255 - v]),
                    ..f
                };
                ensure!(p.route(grip).pulse.0[..2] == [71, 28]);
            }
            eprintln!(
                "APEX{} independent={} trigger-only masked={masked} grip preserved=256",
                if index == 0 { "6 Pro" } else { "4" },
                p.triggers
            );
            if index == 1 {
                ensure!(masked == 256 && !p.wants_trigger());
            }
        }
        Ok(())
    }
    #[test]
    #[ignore = "Real APEX 6 Pro and APEX 4. Require informed physical confirmation."]
    fn apex_split() -> Result<()> {
        ensure!(
            std::env::var("CONNECT_PHYSICAL_PAD_TEST").as_deref()
                == Ok("APEX6-SINGLE-APEX4-DOUBLE")
        );
        let mut pads = Physical::open()?;
        for _ in 0..20 {
            pads.update(true);
            thread::sleep(Duration::from_millis(35));
        }
        let ids = apex_pair(&pads)?;
        for (i, id) in ids.into_iter().enumerate() {
            for _ in 0..=i {
                pads.update(false);
                let dev = pads
                    .0
                    .iter()
                    .flatten()
                    .find(|d| d.id == id)
                    .context("设备已更改")?;
                let t = Instant::now();
                ensure!(
                    unsafe {
                        SDL_GamepadConnected(dev.ptr)
                            && SDL_RumbleGamepad(dev.ptr, 19600, 11900, 220)
                    },
                    "controller unavailable"
                );
                eprintln!(
                    "APEX test {} accepted by {} in {}us",
                    i + 1,
                    id,
                    t.elapsed().as_micros()
                );
                for _ in 0..12 {
                    thread::sleep(Duration::from_millis(20));
                    unsafe { SDL_UpdateGamepads() };
                }
                unsafe {
                    SDL_RumbleGamepad(dev.ptr, 0, 0, 0);
                }
                thread::sleep(Duration::from_millis(270));
            }
            if i == 0 {
                thread::sleep(Duration::from_millis(1000));
            }
        }
        Ok(())
    }
    #[tokio::test]
    async fn newest_per_controller() -> Result<()> {
        let (a, b, tx, rx) = loop_transport().await?;
        let mut gate = crate::haptics::OrderingGate::default();
        let start = Instant::now();
        let mut times = Vec::new();
        for i in 1..=120 {
            let original = Feedback {
                token: i % 2 + 1,
                index: (i % 2) as u8,
                official: i % 4 >= 2,
                pulse: Pulse([i as u8, 40, 0, 0]),
            };
            let tick = || start.elapsed().as_millis() as u64 + 1;
            let t = Instant::now();
            tx.send_datagram(original.encode(28, i, tick()))?;
            let payload =
                tokio::time::timeout(Duration::from_secs(1), rx.read_datagram()).await??;
            ensure!(gate.accept(&payload, 28, tick()) == Some(original));
            ensure!(gate.accept(&payload, 28, tick()).is_none());
            times.push(t.elapsed().as_micros());
        }
        times.sort_unstable();
        eprintln!(
            "120 motor datagrams over encrypted loopback median={}us P95={}us",
            times[60], times[114]
        );
        tokio::join!(a.close(), b.close());
        Ok(())
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "User-confirmed impact tones. Physical guest target must be a separate, verified Apex 4."]
    async fn apex_bridge() -> Result<()> {
        ensure!(std::env::var("CONNECT_PHYSICAL_PAD_TEST").as_deref() == Ok("ENGINE-TO-APEX4"));
        let pattern = std::env::var("CONNECT_PATTERN").unwrap_or_default();
        super::apex_trial::run(pattern == "LONG", pattern == "BRIEF", false).await
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "Authorized hardware check. Two brief low-level adaptive trigger commands with release"]
    async fn dualsense_trigger_path() -> Result<()> {
        ensure!(std::env::var("CONNECT_PHYSICAL_PAD_TEST").as_deref() == Ok("SONY-LR-CLEAR"));
        use crate::haptics::{OrderingGate, Strength};
        let (a, b, tx, rx) = loop_transport().await?;
        let mut pads = Physical::open()?;
        for _ in 0..8 {
            pads.update(true);
            thread::sleep(Duration::from_millis(32));
        }
        let index = pads
            .0
            .iter()
            .position(|p| p.as_ref().is_some_and(|p| p.sony))
            .context("no DualSense")?;
        let mut gate = OrderingGate::default();
        let base = Instant::now();
        for (seq, signal) in [[25, 0], [0, 0], [0, 28], [0, 0]].into_iter().enumerate() {
            pads.update(false);
            let now = || base.elapsed().as_millis() as u64 + 1;
            let pad = pads.0[index].as_mut().context("DualSense unplugged")?;
            ensure!(pad.sony && pad.triggers && unsafe { SDL_GamepadConnected(pad.ptr) });
            let raw = Feedback {
                token: pad.id,
                index: index as u8,
                official: true,
                pulse: Pulse([0, 0, signal[0], signal[1]]),
            };
            tx.send_datagram(raw.encode(7, seq as u32 + 1, now()))?;
            let data =
                tokio::time::timeout(Duration::from_millis(140), rx.read_datagram()).await??;
            let value = gate.accept(&data, 7, now()).context("packet")?;
            ensure!(rules::motor_allowed(true, true, value.token, pad.id));
            let t = Instant::now();
            pad.mix.schedule(pad.route(value), t, Duration::ZERO, false);
            pad.mix
                .drain(t, true, true, pad.triggers, false, Strength::Normal);
            let out = pad.mix.next(t, true, true).context("missing output")?;
            ensure!(
                out.0[..2] == [0, 0]
                    && out.0[2..]
                        .iter()
                        .zip(signal)
                        .all(|(&v, s)| (v == 0) == (s == 0))
            );
            pad.actuate(out);
            ensure!(
                pad.triggers && pad.triggering == (signal != [0, 0]),
                "SDL rejected adaptive packet"
            );
            eprintln!(
                "DS5 accepted independent trigger L{} R{} grip off, {}us",
                out.0[2],
                out.0[3],
                t.elapsed().as_micros()
            );
            thread::sleep(Duration::from_millis(if signal == [0, 0] {
                150
            } else {
                75
            }));
        }
        drop(pads);
        tokio::join!(a.close(), b.close());
        Ok(())
    }
    #[test]
    #[ignore = "Read-only gamepad capability check"]
    fn local_devices() -> Result<()> {
        let mut p = Physical::open()?;
        for _ in 0..20 {
            p.update(true);
            thread::sleep(Duration::from_millis(40));
        }
        unsafe {
            let mut count = 0;
            let list = SDL_GetJoysticks(&mut count);
            eprintln!("SDL joysticks: {count}. XInput mask {:04b}", occupied());
            if !list.is_null() {
                for i in 0..count {
                    let id = *list.add(i as usize);
                    eprintln!(
                        "id {} hardware {:04x}:{:04x} SDL gamepad={} player={}",
                        id.0,
                        SDL_GetJoystickVendorForID(id),
                        SDL_GetJoystickProductForID(id),
                        SDL_IsGamepad(id),
                        SDL_GetGamepadPlayerIndexForID(id)
                    );
                }
                SDL_free(list.cast());
            }
            for d in p.0.iter().flatten() {
                let props = SDL_GetGamepadProperties(d.ptr);
                let vibration =
                    SDL_GetBooleanProperty(props, SDL_PROP_GAMEPAD_CAP_RUMBLE_BOOLEAN, false);
                let tr = SDL_GetBooleanProperty(
                    props,
                    SDL_PROP_GAMEPAD_CAP_TRIGGER_RUMBLE_BOOLEAN,
                    false,
                );
                eprintln!(
                    "SDL {}: sticks={},{} rumble={}, triggers={tr} connected={}",
                    d.id,
                    SDL_GamepadHasAxis(d.ptr, SDL_GAMEPAD_AXIS_LEFTX),
                    SDL_GamepadHasAxis(d.ptr, SDL_GAMEPAD_AXIS_RIGHTX),
                    vibration,
                    SDL_GamepadConnected(d.ptr)
                );
            }
        }
        Ok(())
    }
    #[test]
    #[ignore = "Reads connected gamepad roster, never sends input"]
    fn sdl_discovers_separate_devices() -> Result<()> {
        let mut readers = Physical::open()?;
        for _ in 0..20 {
            readers.update(true);
            thread::sleep(Duration::from_millis(35));
        }
        let n = readers.0.iter().flatten().count();
        ensure!(occupied().count_ones() <= 2);
        let first = Target::open(0)?;
        let second = Target::open(1 << first.slot)?;
        for _ in 0..50 {
            readers.update(true);
            if readers.0.iter().flatten().count() == n + 2 {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        eprintln!(
            "SDL physical baseline {n}, with two neutral controllers {}",
            readers.0.iter().flatten().count()
        );
        assert_eq!(readers.0.iter().flatten().count(), n + 2);
        drop((first, second));
        Ok(())
    }
}

// Tester is mutually exclusive with live emulation. The click refers to
// a physical SDL instance, so a hot plug cannot redirect a test pulse.
pub struct Tester {
    data: crossbeam_channel::Receiver<[Option<crate::model::PadState>; 4]>,
    command: crossbeam_channel::Sender<u32>,
}
impl Tester {
    pub fn open() -> Result<Self> {
        let (tx, data) = crossbeam_channel::bounded(1);
        let (command, rx) = crossbeam_channel::bounded(2);
        thread::Builder::new()
            .name("Connect controllers".into())
            .spawn(move || {
                let _lock = EXCLUSIVE.lock().unwrap_or_else(|e| e.into_inner());
                let Ok(mut pads) = Physical::open() else {
                    return;
                };
                let mut scan = Instant::now();
                loop {
                    let now = Instant::now();
                    let due = now >= scan;
                    if due {
                        scan = now + Duration::from_millis(400);
                    }
                    pads.update(due);
                    if !tx.is_full() {
                        let snapshot = std::array::from_fn(|i| {
                            pads.0[i].as_ref().map(|d| unsafe {
                                let (vid, pid) =
                                    (SDL_GetGamepadVendor(d.ptr), SDL_GetGamepadProduct(d.ptr));
                                let name = match (vid, pid) {
                                    (0x37d7, 0x2502) => "八爪鱼 6 Pro".into(),
                                    (0x054c, 0x0ce6) => "PS5 DualSense".into(),
                                    _ => {
                                        let s = SDL_GetGamepadName(d.ptr);
                                        if s.is_null() {
                                            "游戏手柄".to_owned()
                                        } else {
                                            std::ffi::CStr::from_ptr(s)
                                                .to_string_lossy()
                                                .into_owned()
                                        }
                                    }
                                };
                                let rumble = SDL_GetBooleanProperty(
                                    SDL_GetGamepadProperties(d.ptr),
                                    SDL_PROP_GAMEPAD_CAP_RUMBLE_BOOLEAN,
                                    false,
                                );
                                let st = d.state();
                                crate::model::PadState {
                                    name,
                                    axes: st.axes,
                                    down: st.buttons,
                                    rumble,
                                    instance: d.id,
                                }
                            })
                        });
                        if tx.try_send(snapshot).is_err() {
                            break;
                        }
                    }
                    match rx.recv_timeout(Duration::from_millis(20)) {
                        Ok(id) => {
                            if let Some(d) = pads.0.iter().flatten().find(|p| p.id == id) {
                                d.rumble(Rumble {
                                    index: 0,
                                    large: 84,
                                    small: 43,
                                });
                            }
                        }
                        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                        _ => {}
                    }
                }
            })?;
        Ok(Self { data, command })
    }
    pub fn vibrate(&self, id: u32) {
        let _ = self.command.try_send(id);
    }
    pub fn latest(&self) -> Option<[Option<crate::model::PadState>; 4]> {
        self.data.try_recv().ok()
    }
}
