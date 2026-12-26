use super::*;
use crate::{lan, quality::Settings, rules};
pub(super) enum SendSource {
    Click,
    Key { enter: bool, modifier: bool },
}
impl Ui {
    pub(super) fn popup(&mut self, kind: Popup) {
        if !self.view.active() {
            return;
        }
        let first = !self.view.chat.open;
        if rules::disconnect_confirmed(
            self.view.active(),
            !first,
            self.view.chat.popup == Popup::Disconnect,
            kind == Popup::Disconnect,
        ) {
            self.stop();
            return;
        }
        let had_chat = self.view.chat.chatting();
        let had_quick = self.view.chat.quick();
        let (chat, quick) = match kind {
            Popup::Quick => (had_chat, !had_quick),
            Popup::Chat => (!had_chat, had_quick),
            Popup::Disconnect => (false, false),
        };
        if !chat && !quick && kind != Popup::Disconnect {
            self.hide_chat(true);
            return;
        }
        let host = self.view.host();
        let mut game = host_chat::game_window();
        if host && chat && !had_chat && game == self.windows.chat {
            // Replacing a focused disconnect prompt on this same HWND.
            unsafe {
                let previous = self.windows.previous;
                if !previous.is_null() && IsWindow(previous) != 0 && previous != game {
                    ShowWindow(game, SW_HIDE);
                    SetForegroundWindow(previous);
                    game = host_chat::game_window();
                }
            }
        }
        let pause = rules::panel_pauses_input(host, kind == Popup::Disconnect);
        if let Some(s) = &self.view.session {
            let g = &s.link.guard;
            g.host_panels(
                if host && chat {
                    self.windows.chat as isize
                } else {
                    0
                },
                if host && quick {
                    self.windows.quick as isize
                } else {
                    0
                },
            );
            if g.shield.load(Ordering::Acquire) != pause {
                self.view.issue(Action::PauseControl(pause));
            }
        }
        if first {
            self.view.chat.open = true;
            if !host {
                self.player.begin_overlay(&self.view);
                self.player.focus_change(&self.view, false);
            }
        }
        let panel = if chat {
            Popup::Chat
        } else if quick {
            Popup::Quick
        } else {
            Popup::Disconnect
        };
        self.view.chat.popup = panel;
        self.view.chat.together = chat && quick;
        self.view.chat.relative = self.player.relative;
        self.view.chat.fullscreen = self.player.fullscreen();
        if !had_chat && chat {
            self.view.chat.unread = 0;
            self.view.chat.scroll = 0;
            self.bubbles.clear(self.windows.main);
        }
        if had_chat && !chat {
            self.stop_typing();
            self.close_host_edit();
        }
        if !chat || !had_chat {
            self.chat = Touch::default();
            self.chat_scroll = None;
        }
        if !quick || !had_quick {
            self.quick = Touch::default();
        }
        if !self
            .windows
            .popup(panel, chat && quick, first, self.animations)
        {
            self.hide_chat(true);
            self.note("无法隐藏串流中的浮窗，已取消显示");
            return;
        }
        if host && chat && !had_chat {
            let Ok(edit) = host_chat::HostEdit::open(self.windows.main, self.windows.chat, game)
            else {
                self.hide_chat(false);
                self.note("无法保持当前窗口焦点，请回到游戏后重新打开聊天");
                return;
            };
            self.host_edit = Some(edit);
            if !self.view.chat.draft.spelling.is_empty() {
                self.view.chat.draft.pending = true;
                self.host_lookup();
            }
        }
        self.paint_overlay = true;
        self.prepare_ime = !host && chat && !had_chat;
        if !chat && self.bubbles.reveal_sent(self.windows.main, self.animations) {
            self.wake_animation();
        }
        if !chat
            && self.view.chat.typing
            && self
                .bubbles
                .typing(self.windows.main, true, self.animations)
        {
            self.wake_animation();
        }
        if self.animations {
            self.wake_animation();
        }
        invalidate(self.windows.main);
    }
    pub(super) fn hide_chat(&mut self, restore: bool) {
        self.close_host_edit();
        if !self.view.chat.open {
            return;
        }
        self.chat_scroll = None;
        self.prepare_ime = false;
        self.paint_overlay = false;
        self.stop_typing();
        self.view.chat.together = false;
        self.quick = Touch::default();
        self.player.finish_overlay(
            &self.view,
            restore
                && self.windows.previous == self.windows.player
                && unsafe {
                    [self.windows.chat, self.windows.quick].contains(&GetForegroundWindow())
                },
        );
        self.windows.hide_chat(restore);
        self.view.chat.open = false;
        if let Some(s) = &self.view.session {
            s.link.guard.host_panels(0, 0);
        }
        self.chat = Touch::default();
        if self.view.active() && restore {
            if self.view.chat.typing
                && self
                    .bubbles
                    .typing(self.windows.main, true, self.animations)
            {
                self.wake_animation();
            }
            if self.bubbles.reveal_sent(self.windows.main, self.animations) {
                self.wake_animation();
            }
            if !self.view.host()
                || self
                    .view
                    .session
                    .as_ref()
                    .is_some_and(|s| s.link.guard.shield.load(Ordering::Acquire))
            {
                self.view.issue(Action::PauseControl(false));
            }
            if !self.view.host() {
                self.player.focus_change(&self.view, true);
            }
        }
    }
    pub(super) fn edited(&mut self, has_text: bool) {
        if !self.view.chat.chatting() || !has_text && self.typing_until.is_none() {
            return;
        }
        // Committing an IME candidate can clear and repopulate the field in
        // separate messages. Keep one lease across that transition.
        let until =
            Instant::now() + std::time::Duration::from_millis(if has_text { 3000 } else { 360 });
        if self.typing_until.replace(until).is_none() {
            self.typing_tick();
        }
    }
    pub(super) fn typing_tick(&mut self) {
        let Some(left) = self
            .typing_until
            .and_then(|t| t.checked_duration_since(Instant::now()))
        else {
            self.stop_typing();
            return;
        };
        if !self.view.chat.chatting() || !self.view.active() {
            self.stop_typing();
            return;
        }
        self.view.issue(Action::Typing(true));
        unsafe {
            SetTimer(
                self.windows.main,
                TIMER_TYPING_SEND,
                left.as_millis().clamp(10, 600) as u32,
                None,
            );
        }
    }
    pub(super) fn stop_typing(&mut self) {
        if self.typing_until.take().is_some() {
            unsafe {
                KillTimer(self.windows.main, TIMER_TYPING_SEND);
            }
            self.view.issue(Action::Typing(false));
        }
    }
    pub(super) fn peer_typing(&mut self, active: bool) {
        self.peer_until = active.then(|| Instant::now() + std::time::Duration::from_millis(2600));
        unsafe {
            KillTimer(self.windows.main, TIMER_TYPING);
            if active {
                SetTimer(self.windows.main, TIMER_TYPING, 2600, None);
            }
        }
        if self.view.chat.typing == active {
            return;
        }
        self.view.chat.typing = active;
        if self.view.chat.chatting() {
            invalidate(self.windows.chat);
        }
        if self.view.chat.quick() {
            invalidate(self.windows.quick);
        }
        if !self.view.chat.chatting()
            && self
                .bubbles
                .typing(self.windows.main, active, self.animations)
        {
            self.wake_animation();
        }
    }
    pub(super) fn send_chat(&mut self, source: SendSource) {
        if !self.view.chat.chatting() || !self.view.active() {
            return;
        }
        let host = self.view.host();
        if host
            && self
                .host_edit
                .as_ref()
                .is_none_or(|_| self.view.chat.draft.paused)
        {
            return;
        }
        let original = if host {
            self.view.chat.draft.text.clone()
        } else {
            read_text(self.windows.line)
        };
        let s = clean_message(&original);
        let composing = if host {
            !self.view.chat.draft.spelling.is_empty()
        } else {
            composing(self.windows.line)
        };
        let (clicked, enter, modifier) = match source {
            SendSource::Click => (true, false, false),
            SendSource::Key { enter, modifier } => (false, enter, modifier),
        };
        if !rules::chat_send(clicked, enter, modifier, composing, !s.is_empty()) {
            return;
        }
        if self.view.issue(Action::Chat(s.clone())) {
            #[cfg(not(test))]
            if !self.view.prefs.quiet_chat {
                audio::bubble(true);
            }
            self.chat_scroll = None;
            self.stop_typing();
            self.bubbles.sent(s.clone());
            self.view.chat.push(s, true);
            self.paint_overlay = true;
            if host {
                self.view.chat.draft.text.clear();
                self.view.chat.draft.caret = 0;
                self.view.chat.draft.selected = false;
            } else {
                platform::text(self.windows.line, "");
            }
        }
        if !host {
            unsafe {
                SetFocus(self.windows.line);
            }
        }
        invalidate(self.windows.chat);
    }
    pub(super) fn dismiss_editor(&mut self) {
        if !self.view.first {
            self.windows.release_name();
        }
    }
    fn dismiss_admin(&mut self, reason: &str) {
        if matches!(
            self.view.modal,
            Some(Modal::NodeSettings | Modal::ConfirmNodeUpgrade(_) | Modal::Members | Modal::ConfirmTrust(_) | Modal::ConfirmForget(_))
        ) {
            self.dismiss();
            self.note(reason);
        }
    }
    pub(super) fn dismiss(&mut self) {
        if self.view.modal == Some(Modal::NodeSettings) {
            unsafe { KillTimer(self.windows.main, TIMER_POLICY); }
            self.view.policy.reset();
            self.main.targets.clear();
        }
        self.view.modal = None;
        self.dismiss_editor();
        self.view.page_no = 0;
        if self.panel.take().is_some() {
            unsafe {
                KillTimer(self.windows.main, TIMER_PADS);
            }
            self.view.pads = Default::default();
        }
    }
    fn change_flip(&mut self, new: bool) {
        let Some(key) = audio::default_device().ok() else {
            self.note("未检测到默认播放设备");
            return;
        };
        if audio::save_calibration(&key, new).is_err() {
            self.note("保存校正失败");
            return;
        }
        self.view.device = Some(key);
        self.view.flip = new;
        self.view
            .issue(Action::AudioChanged(self.view.prefs.playback_swap));
    }
    fn connect(&mut self, d: Device, host: bool, access: Access) {
        if self.queued
            || self.view.session.is_some()
            || self.view.audio_testing
            || self.view.update.progress.is_some()
            || self.view.status != Status::Online
            || self
                .view
                .tunnel
                .as_ref()
                .is_some_and(|t| t.link.device.id != d.id || !matches!(t.stage, lan::Stage::Up(..)))
        {
            self.note("请等待当前操作完成");
            return;
        }
        let nearby = std::mem::take(&mut self.view.nearby);
        self.queued = self.send(Command::Dial(d, host, access, nearby));
        if !self.queued {
            self.note("暂时无法开始连接");
        }
    }
    fn save(&mut self, old: &Prefs) {
        let prefs = &self.view.prefs;
        if install::save(prefs).is_err() {
            self.view.prefs = old.clone();
            self.note("无法保存设置，请检查文件夹权限");
            return;
        }
        self.send(Command::Prefs(prefs.clone()));
        if old.feedback != prefs.feedback {
            self.view.issue(Action::Feedback(prefs.feedback));
        }
        if old.settings != prefs.settings {
            self.view.issue(Action::Settings(prefs.settings));
        }
        if old.playback_swap != prefs.playback_swap {
            self.view.issue(Action::AudioChanged(prefs.playback_swap));
        }
        if prefs.no_logs {
            self.trace.stop();
            self.view.scan = self.view.scan.wrapping_add(1);
            unsafe { KillTimer(self.windows.main, TIMER_LOGS); }
            if self.view.logs != LogState::Sending {
                self.view.logs = LogState::Empty;
            }
        } else if old.no_logs {
            self.scan_logs();
        }
    }
    pub(super) fn auto_logs(&mut self) {
        // No periodic polling. Resume on the next presence/session event,
        // or once after a failed or too closely spaced transfer.
        if !self.view.can_upload() || self.queued {
            return;
        }
        if let Some(at) = self.view.logs_after {
            let wait = at.saturating_duration_since(Instant::now());
            if !wait.is_zero() {
                unsafe { SetTimer(self.windows.main, TIMER_LOGS, (wait.as_millis() as u32).max(20), None); }
                return;
            }
        }
        if let Some(dir) = self.view.path.clone() {
            if self.send(Command::UploadLogs(dir)) {
                self.view.scan = self.view.scan.wrapping_add(1);
                self.view.logs = LogState::Sending;
                self.view.logs_after = Some(Instant::now() + std::time::Duration::from_secs(11));
            } else {
                unsafe { SetTimer(self.windows.main, TIMER_LOGS, 15000, None); }
            }
        }
    }
    pub(super) fn scan_logs(&mut self) {
        if (!crate::net::profile().reports && !cfg!(test))
            || self.view.first || self.view.prefs.no_logs || self.view.logs == LogState::Sending
        {
            return;
        }
        let Some(dir) = self.view.path.clone() else {
            return;
        };
        self.view.scan = self.view.scan.wrapping_add(1);
        let ticket = self.view.scan;
        self.view.logs = LogState::Empty;
        let flushed = self.trace.flush_ticket();
        let events = self.events.clone();
        // At startup, after a connection or on update failure. No polling or
        // filesystem work on the paint path, even on a slow portable drive.
        if std::thread::Builder::new()
            .name("Connect log scan".into())
            .spawn(move || {
                if let Some(rx) = flushed {
                    let _ = rx.recv_timeout(std::time::Duration::from_secs(4));
                }
                events.send(Event::LogScan(
                    ticket,
                    crate::diagnostics::pending(&dir).ok(),
                ));
            })
            .is_err()
        {
            self.note("暂时无法检查日志");
        }
    }
    fn done(&mut self) {
        if self.view.first {
            let Some(dir) = self.view.destination() else {
                self.tap(Tap::Drive);
                return;
            };
            match install::first_run(dir, self.view.me.id, self.view.theme.chosen()) {
                Ok(p) => {
                    self.view.first = false;
                    self.reclaim_later(2450);
                    self.view.prefs = p.clone();
                    self.apply_theme(p.dark);
                    self.view.me.name = p.name.clone();
                    self.dismiss();
                    locate(
                        self.windows.main,
                        self.windows.main,
                        self.view.width,
                        self.view.height,
                        self.windows.scale,
                        true,
                    );
                    self.send(Command::GoOnline(p));
                    self.scan_logs();
                }
                Err(e) => self.note(&e.to_string()),
            }
        } else if self.view.modal == Some(Modal::Rename) {
            let name = read_text(self.windows.name).trim().to_owned();
            if !connect_link::valid_label(&name, 16) {
                self.note("请输入 1 至 16 个可见字符");
                return;
            }
            let mut p = self.view.prefs.clone();
            p.name = name;
            if install::save(&p).is_err() {
                self.note("昵称保存失败");
                return;
            }
            self.view.prefs = p.clone();
            self.view.me.name = p.name.clone();
            self.dismiss();
            self.send(Command::Prefs(p));
        }
    }
    pub(super) fn emergency_stop(&mut self) {
        self.disconnect_lan();
        self.stop();
        if self.view.prefs.auto_lan {
            self.view.prefs.auto_lan = false;
            self.view.mesh.clear();
            self.windows.hotkeys(false, self.view.lan_active());
            self.send(Command::Prefs(self.view.prefs.clone()));
            if install::save(&self.view.prefs).is_err() {
                self.note("本次已停止组网，设置未保存");
            } else {
                self.note("已停止串流并关闭自动组网");
            }
        }
    }
    pub(super) fn tap(&mut self, tap: Tap) {
        if self.quit {
            return;
        }
        let old = self.view.prefs.clone();
        let modal = self.view.modal.is_some();
        let page = self.view.page;
        self.main.key = None;
        match tap {
            Tap::Theme(dark) => {
                if self.view.first {
                    self.view.theme.choose(dark);
                } else if self.view.prefs.dark != dark {
                    self.view.prefs.dark = dark;
                    if install::save(&self.view.prefs).is_err() {
                        self.view.prefs.dark = old.dark;
                        self.note("无法保存外观，请检查数据文件夹权限");
                        return;
                    }
                }
                self.apply_theme(dark);
                return;
            }
            Tap::Min => self.minimize(),
            Tap::Close => self.close(self.windows.main),
            Tap::Go(page) => {
                if matches!(self.view.modal, Some(Modal::Connect(_))) {
                    self.dismiss();
                    self.view.show_tab(0);
                }
                self.view.page = page;
                self.view.page_no = 0;
                self.scroll_to = None;
                self.scroll_drag = None;
                unsafe {
                    if page == Page::Settings {
                        SetTimer(self.windows.main, TIMER_DEVICE, 10000, None);
                    } else {
                        KillTimer(self.windows.main, TIMER_DEVICE);
                    }
                }
                if page == Page::Settings {
                    if self.view.gpu.is_empty() {
                        self.local_hardware();
                    }
                    self.view.device = audio::default_device().ok();
                    self.view.flip = self.view.device.as_deref().is_some_and(audio::calibrated);
                }
            }
            Tap::Jump(j) => {
                self.scroll_to = None;
                self.scroll_drag = None;
                self.main.previous = Some(Tap::Jump(self.view.section()));
                self.view.show_tab(j);
                self.main.down = None;
                self.main.targets.clear();
                if self.animations {
                    self.main.action = Some((tap, Instant::now()));
                    self.wake_animation();
                }
            }
            Tap::Physical => {
                if self.view.busy() || self.queued || self.view.linked() {
                    self.note("请在结束串流和组网后切换网络");
                } else {
                    self.view.prefs.system_network = !self.view.prefs.system_network;
                    self.view.network = "正在重新连接";
                }
            }
            Tap::AutoLan => {
                self.dismiss();
                self.view.prefs.auto_lan = !self.view.prefs.auto_lan;
                if !self.view.prefs.auto_lan {
                    self.view.mesh.clear();
                    self.windows
                        .hotkeys(self.view.active(), self.view.lan_active());
                }
            }
            Tap::MinimizeToTray => {
                self.view.prefs.minimize_to_tray = !self.view.prefs.minimize_to_tray
            }
            Tap::Copy(id) => {
                if matches!(self.view.modal, Some(Modal::Connect(_)))
                    && self.view.pair_choice(id).is_none()
                {
                    self.dismiss();
                }
                if let Some(ip) = self.view.ip(id) {
                    if platform::copy_address(self.windows.main, ip) {
                        self.note("已复制虚拟 IP");
                    } else {
                        self.note("剪贴板正在使用中，请稍后重试");
                    }
                }
            }
            Tap::Connection(id) => {
                if let Some(d) = self.view.peer(id) {
                    self.view.nearby = false;
                    self.view.modal = Some(Modal::Connect(d));
                }
            }
            Tap::Nearby => {
                if matches!(self.view.modal, Some(Modal::Connect(_) | Modal::Share(_)))
                    || self.view.session.as_ref().is_some_and(|s| s.phase == Phase::Ringing
                        && s.link.guard.nearby_requested.load(std::sync::atomic::Ordering::Acquire))
                {
                    self.view.nearby = !self.view.nearby;
                }
            }
            Tap::Lan(id) => {
                if let Some(d) = self.view.peer(id)
                    && self.view.pair_choice(id).is_none()
                {
                    self.view.modal = Some(Modal::Network(d));
                }
            }
            Tap::Pair(id, on) => {
                // Revalidate after pointer-down. The peer may have changed
                // the selection, disconnected, or left sparse mode meanwhile.
                if self.view.pair_choice(id) != Some(on)
                    || self.view.update.progress.is_some()
                    || self
                        .view
                        .session
                        .as_ref()
                        .is_some_and(|s| !s.active() || s.link.peer.id != id)
                {
                    self.note("设备状态已改变，请重新选择");
                } else if self.send(Command::Pair(id, on)) {
                    if matches!(self.view.modal, Some(Modal::Connect(_))) {
                        let page = self.view.page_no;
                        self.dismiss();
                        self.view.page_no = page;
                    }
                    self.note(if on {
                        "正在连接虚拟局域网"
                    } else {
                        "正在断开组网"
                    });
                } else {
                    self.note("节点连接不可用，请稍后重试");
                }
            }
            Tap::DisconnectLan => {
                self.dismiss();
                self.disconnect_lan();
            }
            Tap::Name => {
                if self.windows.show_name(&self.view.me.name) {
                    self.view.modal = Some(Modal::Rename);
                } else {
                    self.note("无法打开昵称输入框");
                }
            }
            Tap::Done => {
                self.done();
                invalidate(self.windows.main);
                return;
            }
            Tap::Drive => {
                match platform::choose_folder(self.windows.main, self.view.destination()) {
                    Ok(Some(parent)) => {
                        let dest = install::folder(&parent);
                        if self.view.first {
                            self.view.path = Some(dest);
                        } else if !self.view.busy() && !self.queued {
                            self.trace.stop();
                            match install::relocate(&dest, &self.view.prefs) {
                                Ok(()) => {
                                    self.view.path = Some(dest);
                                    self.scan_logs();
                                    self.note("数据保存位置已更新");
                                }
                                Err(e) => self.note(&e.to_string()),
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(e) => self.note(&e.to_string()),
                }
            }
            Tap::Admit(id) => {
                if let Some(p) = self.view.roster.pending.iter().find(|p| p.id == id) {
                    self.view.modal = Some(Modal::ConfirmTrust(p.clone()));
                }
            }
            Tap::Ignore(id) => {
                self.dismiss();
                self.send(Command::Manage(id, false));
            }
            Tap::Members => {
                if !self.view.admin() {
                    return;
                }
                self.view.modal = Some(Modal::Members);
                self.view.page_no = 0;
            }
            Tap::NodeSettings => {
                if !self.view.admin() || self.view.dialog() {
                    return;
                }
                self.view.policy.reset();
                self.view.modal = Some(Modal::NodeSettings);
                self.request_policy(false);
            }
            Tap::ReviewNodeUpgrade => {
                if self.view.admin() && self.view.modal == Some(Modal::NodeSettings)
                    && self.view.policy.pending.is_none() && !self.view.policy.dirty()
                    && let Some(pkg) = self.view.node_offer.clone()
                {
                    if self.view.busy() || self.queued {
                        self.note("请在串流和传输结束后再更新节点");
                        return;
                    }
                    self.dismiss();
                    self.view.modal = Some(Modal::ConfirmNodeUpgrade(pkg));
                    self.main.targets.clear();
                }
            }
            Tap::PolicyRead => self.request_policy(false),
            Tap::PolicySave => self.request_policy(true),
            Tap::PolicyToggle(setting) => {
                if self.view.admin() && self.view.modal == Some(Modal::NodeSettings) {
                    self.view.policy.toggle(setting);
                }
            }
            Tap::Remove(id) => {
                if let Some(member) = self.view.roster.member(id) {
                    self.view.modal = Some(Modal::ConfirmForget(member));
                }
            }
            Tap::View(id) => {
                self.dismiss();
                if let Some(d) = self.view.peer(id) {
                    self.connect(d, false, self.view.prefs.access)
                } else {
                    self.note("对方已离线");
                }
            }
            Tap::Share(id) => {
                if let Some(d) = self.view.peer(id) {
                    self.view.modal = Some(Modal::Share(d));
                    self.view.local_access = self.view.prefs.access;
                }
            }
            Tap::Confirm => {
                let modal = self.view.modal.clone();
                self.dismiss();
                match modal {
                    Some(Modal::ConfirmTrust(p)) => {
                        if self.view.roster.pending.contains(&p) {
                            self.send(Command::Manage(p.id, true));
                        } else {
                            self.note("设备信息已改变，请重新核对");
                        }
                    }
                    Some(Modal::ConfirmForget(member)) => {
                        if self.view.roster.member(member.id).as_ref() == Some(&member) {
                            self.send(Command::Manage(member.id, false));
                        } else {
                            self.note("设备信息已改变，请重新核对");
                        }
                    }
                    Some(Modal::Share(d)) => self.connect(d, true, self.view.local_access),
                    Some(Modal::Network(d)) => self.join_network(d),
                    Some(Modal::LanIncoming) => {
                        if let Some(t) = &self.view.tunnel {
                            t.link.accept();
                        }
                    }
                    Some(Modal::ConfirmNodeUpgrade(offer)) => {
                        if self.view.admin() && self.view.roster.node_updates
                            && !self.queued && !self.view.busy()
                            && self.view.node_offer.as_ref() == Some(&offer)
                            && self.send(Command::ApplyNodeUpgrade {offer, expires: Instant::now() + std::time::Duration::from_secs(5)})
                        {
                            self.view.node_offer = None;
                            self.note("已请求应用更新，等待节点确认");
                        } else { self.note("更新内容或连接已改变，请重新核对"); }
                    }
                    Some(Modal::Upgrade) => self.update(true),
                    Some(Modal::Exit) => self.quit(),
                    Some(Modal::Switch(d, host)) => {
                        self.switch = Some((d, host, self.view.local_access));
                        self.stop();
                    }
                    Some(Modal::TestAudio) if !self.view.busy() => {
                        let output = self.events.clone();
                        self.view.audio_testing = true;
                        if std::thread::Builder::new()
                            .name("Connect channel test".into())
                            .spawn(move || {
                                let device = audio::default_device().unwrap_or_default();
                                let result = audio::channel_test().ok().flatten();
                                output.send(Event::Calibration(device, result));
                            })
                            .is_err()
                        {
                            self.view.audio_testing = false;
                            self.note("无法启动检测");
                        }
                    }
                    _ => {}
                }
            }
            Tap::Cancel => {
                if self.view.modal == Some(Modal::Upgrade) {
                    self.view.update.dismissed =
                        self.view.update.offered.as_ref().map(|p| p.update.build);
                }
                if self.view.modal == Some(Modal::Downloading) {
                    return;
                }
                if self.view.modal == Some(Modal::LanIncoming) {
                    self.disconnect_lan();
                }
                if self
                    .view
                    .session
                    .as_ref()
                    .is_some_and(|s| s.phase == Phase::Ringing)
                {
                    self.stop();
                }
                self.dismiss();
            }
            Tap::Refresh => {
                self.send(Command::Retry);
            }
            Tap::Previous => self.view.page_no = self.view.page_no.saturating_sub(1),
            Tap::Next => self.view.page_no = (self.view.page_no + 1).min(16),
            Tap::Access(i) => self.view.prefs.access.toggle(i),
            Tap::LiveAccess(i) => {
                if self.view.dialog() && !(self.view.chat.quick()) {
                    self.view.local_access.toggle(i);
                } else if let Some(s) = &mut self.view.session {
                    if s.link.hosting && s.active() {
                        s.access.toggle(i);
                        s.link.issue(Action::SetAccess(s.access));
                    }
                }
            }
            Tap::Res(n) => self.view.prefs.settings.height = n,
            Tap::Fps(n) => self.view.prefs.settings.fps = n,
            Tap::Rate(n) => self.view.prefs.settings.mbps = n,
            Tap::Auto => self.view.prefs.settings = Settings::default(),
            Tap::HDR => {
                let s = &mut self.view.prefs.settings;
                s.sdr_only = !(s.sdr_only || s.h264_only);
                if !s.sdr_only {
                    s.h264_only = false;
                }
            }
            Tap::Legacy => self.view.prefs.settings.h264_only = !self.view.prefs.settings.h264_only,
            Tap::Scale(n) => self.view.prefs.sensitivity = Some(n),
            Tap::Feedback(mode) => self.view.prefs.feedback.mode = mode,
            Tap::Power(power) => self.view.prefs.feedback.strength = power,
            Tap::DriveKind(drive) => self.view.prefs.feedback.drive = drive,
            Tap::ShareEffects => {
                self.view.prefs.feedback.no_share = !self.view.prefs.feedback.no_share
            }
            Tap::PopSound => self.view.prefs.quiet_chat = !self.view.prefs.quiet_chat,
            Tap::PlaySwap => self.view.prefs.playback_swap = !self.view.prefs.playback_swap,
            Tap::SendSwap => self.change_flip(!self.view.flip),
            Tap::Tones => self.view.modal = Some(Modal::TestAudio),
            Tap::Gamepads => {
                if self.view.busy() {
                    return;
                }
                if let Ok(panel) = pads::Tester::open() {
                    self.panel = Some(panel);
                    self.view.modal = Some(Modal::Pads);
                    unsafe {
                        SetTimer(self.windows.main, TIMER_PADS, 50, None);
                    }
                } else {
                    self.note("无法打开手柄检测");
                }
            }
            Tap::Vibrate(i) => {
                if let Some(Some(p)) = self.view.pads.get(i) {
                    if let Some(panel) = &self.panel {
                        panel.vibrate(p.instance);
                    }
                }
            }
            Tap::Logging => {
                self.view.prefs.no_logs = !self.view.prefs.no_logs;
            }
            Tap::ClearLogs => {
                if self.view.logs == LogState::Sending {
                    self.note("上传完成后可以清空日志");
                    return;
                }
                self.view.scan = self.view.scan.wrapping_add(1);
                self.trace.stop();
                let removed = self
                    .view
                    .destination()
                    .is_some_and(|d| crate::diagnostics::clear(d).is_ok());
                if removed {
                    self.view.logs = LogState::Empty;
                } else {
                    self.scan_logs();
                }
                self.note(if removed {
                    "本机诊断日志已清空"
                } else {
                    "清理未完成，请检查文件夹权限"
                });
            }
            Tap::OpenLogs => {
                if let Some(folder) = self
                    .view
                    .destination()
                    .and_then(|d| crate::diagnostics::folder(d).ok())
                {
                    let ok = unsafe {
                        windows_sys::Win32::UI::Shell::ShellExecuteW(
                            self.windows.main,
                            utf16("open").as_ptr(),
                            utf16(&folder.to_string_lossy()).as_ptr(),
                            null(),
                            null(),
                            SW_SHOWNORMAL,
                        )
                    };
                    if ok as usize <= 32 {
                        self.note("无法打开诊断文件夹");
                    }
                } else {
                    self.note("无法打开诊断文件夹");
                }
            }
            Tap::Info => self.view.modal = Some(Modal::Credits),
            Tap::Accept => {
                if let Some(s) = &mut self.view.session {
                    if s.phase == Phase::Ringing {
                        let nearby = std::mem::take(&mut self.view.nearby)
                            && s.link.guard.nearby_requested.load(std::sync::atomic::Ordering::Acquire);
                        s.link.guard.nearby_agreed.store(nearby, std::sync::atomic::Ordering::Release);
                        s.link.issue(Action::Accept(self.view.local_access));
                        s.phase = Phase::Calling;
                    }
                }
                self.dismiss();
            }
            Tap::End => self.stop(),
            Tap::Chat => self.popup(Popup::Chat),
            Tap::Quick => self.popup(Popup::Quick),
            Tap::AskEnd => self.popup(Popup::Disconnect),
            Tap::Pointer => {
                self.player.switch_mouse(&self.view);
                self.view.chat.relative = self.player.relative;
            }
            Tap::Fullscreen => {
                if self.view.active() && !self.view.host() {
                    self.player.toggle_fullscreen();
                    self.view.chat.fullscreen = self.player.fullscreen();
                }
            }
            Tap::CloseChat if self.view.chat.together => self.popup(Popup::Chat),
            Tap::CloseQuick => self.popup(Popup::Quick),
            Tap::CloseChat => self.hide_chat(true),
            Tap::Send if self.host_edit.is_some() => self.host_key(host_chat::Key::Enter),
            Tap::Send => self.send_chat(SendSource::Click),
            Tap::PickCandidate(i) => self.host_key(host_chat::Key::Select(i)),
            Tap::Language => self.host_key(host_chat::Key::Toggle),
            Tap::Follow => {
                self.chat_scroll = None;
                self.view.chat.scroll = 0;
                self.view.chat.unread = 0;
                invalidate(self.windows.chat);
            }
            Tap::Return => {
                if !self.view.host() && self.view.active() {
                    platform::focus(self.windows.player)
                }
            }
            Tap::Swap => {
                if self.view.modal == Some(Modal::NodeSettings) {
                    self.dismiss();
                }
                if let Some(s) = &self.view.session {
                    self.view.local_access = self.view.prefs.access;
                    self.view.modal = Some(Modal::Switch(s.link.peer.clone(), !s.link.hosting));
                }
            }
        }
        if self.view.prefs != old {
            self.save(&old);
        }
        if self.view.chat.open {
            if self.animations {
                if self.view.chat.quick() {
                    self.quick.action = Some((tap, Instant::now()));
                }
                if self.view.chat.chatting() {
                    self.chat.action = Some((tap, Instant::now()));
                }
                self.wake_animation();
            }
            invalidate(self.windows.chat);
            if self.view.chat.quick() {
                invalidate(self.windows.quick);
            }
        }
        if !self.quit && self.animations {
            if self.view.page != page || (modal && !self.view.dialog()) {
                self.main.transitioning = Some(Instant::now());
            }
            if matches!(
                tap,
                Tap::Physical
                    | Tap::Nearby
                    | Tap::AutoLan
                    | Tap::MinimizeToTray
                    | Tap::ShareEffects
                    | Tap::Feedback(_)
                    | Tap::Power(_)
                    | Tap::DriveKind(_)
                    | Tap::Access(_)
                    | Tap::LiveAccess(_)
                    | Tap::HDR
                    | Tap::Legacy
                    | Tap::Logging
                    | Tap::PolicyToggle(_)
                    | Tap::PopSound
                    | Tap::PlaySwap
                    | Tap::SendSwap
                    | Tap::Res(_)
                    | Tap::Fps(_)
                    | Tap::Rate(_)
                    | Tap::Scale(_)
            ) {
                self.main.previous = match tap {
                    Tap::Feedback(_) => Some(Tap::Feedback(old.feedback.mode)),
                    Tap::Power(_) => Some(Tap::Power(old.feedback.strength)),
                    Tap::DriveKind(_) => Some(Tap::DriveKind(old.feedback.drive)),
                    Tap::Scale(_) => Some(Tap::Scale(old.sensitivity.unwrap_or(100))),
                    Tap::Res(_) => Some(Tap::Res(old.settings.height)),
                    Tap::Fps(_) => Some(Tap::Fps(old.settings.fps)),
                    Tap::Rate(_) => Some(Tap::Rate(old.settings.mbps)),
                    _ => None,
                };
                self.main.action = Some((tap, Instant::now()));
            }
            if self.main.motion() {
                self.wake_animation();
            }
        }
        invalidate(self.windows.main);
    }
    fn update(&mut self, manual: bool) {
        if self.view.busy() || self.view.first || self.view.dialog() || self.queued {
            return;
        }
        if let Some(staged) = self.view.update.staged.take() {
            self.view.update.progress = Some(100);
            match staged.apply(self.view.session.is_none() && !self.queued) {
                Ok(()) => self.quit(),
                Err(e) => self.event(Event::UpdateError(install::UpdateFailure::from_err(
                    &e,
                    install::UpdateStage::Verify,
                ))),
            }
        } else if self.view.status == Status::Online || crate::net::PORTABLE {
            if let Some(package) = self.view.update.offered.clone() {
                if self.send(if manual {
                    Command::DownloadManual(package)
                } else {
                    Command::Download(package)
                }) {
                    self.view.update.progress = Some(0);
                    self.view.update.failure = None;
                    if !self.minimized() {
                        self.view.modal = Some(Modal::Downloading);
                    }
                }
            }
        }
    }
    pub(super) fn auto_update(&mut self) {
        let Some(info) = self.view.update.offered.as_ref() else {
            return;
        };
        if self.view.update.dismissed == Some(info.update.build)
            || (self.view.update.failure.is_some() && self.minimized())
            || self.switch.is_some()
            || self.view.update.progress.is_some()
            || (!crate::net::PORTABLE && self.view.status != Status::Online)
            || self.view.first
            || self.quit
        {
            return;
        }
        if self.view.busy() || self.queued || self.view.dialog() {
            if self.view.modal != Some(Modal::Upgrade)
                && self.view.session.is_none()
                && self.view.tunnel.is_none()
            {
                unsafe {
                    SetTimer(self.windows.main, TIMER_INSTALL, 5000, None);
                }
            }
            return;
        }
        // The release type is covered by the signature already verified in
        // the network worker. Honour manual mode and never interrupt a session.
        if !self.view.linked()
            && self.view.update.failure.is_none()
            && info.update.version.ends_with("-critical")
            && !self.view.prefs.manual_updates
        {
            self.update(false);
        } else if self.minimized() {
            if !self.view.linked() && !self.view.prefs.manual_updates {
                self.update(false);
            }
        } else {
            self.view.modal = Some(Modal::Upgrade);
            self.main.targets.clear();
            self.main.down = None;
            self.main.key = None;
            invalidate(self.windows.main);
        }
    }
    pub(super) fn event(&mut self, e: Event) {
        let linked = self.view.lan_active();
        let finished = matches!(
            e,
            Event::End(..) | Event::LanEnd(..) | Event::UpdateError(_)
        );
        if !self.view.first && !self.view.prefs.no_logs && !matches!(e, Event::Reachability { .. })
        {
            if let Some(dir) = self.view.destination() {
                self.trace.record(dir, &e);
                if matches!(e, Event::Established(..))
                    && let Some((ipv6, udp, varies)) = self.view.connectivity
                {
                    self.trace
                        .record(dir, &Event::Reachability { ipv6, udp, varies });
                }
            }
        }
        match e {
            Event::LogScan(ticket, pending) => {
                if ticket == self.view.scan && self.view.logs != LogState::Sending {
                    self.view.logs = if pending == Some(true) {
                        LogState::Ready
                    } else {
                        LogState::Empty
                    };
                    self.auto_logs();
                }
            }
            Event::LogUpload(outcome) => {
                if self.view.prefs.no_logs {
                    self.view.logs = LogState::Empty;
                } else if matches!(outcome, UploadResult::Failed | UploadResult::ReceiptFailed) {
                    self.view.logs = LogState::Ready;
                    self.view.logs_after = Some(Instant::now() + std::time::Duration::from_secs(65));
                    self.auto_logs();
                } else {
                    self.view.logs = LogState::Sent;
                    // A new call may have finished while the receipt was in flight.
                    self.scan_logs();
                }
            }
            Event::Policy(ticket, reply) => self.receive_policy(ticket, reply),
            Event::NodeUpgrade(offer) => {
                if self.view.admin() && self.view.roster.node_updates {
                    if matches!(&self.view.modal, Some(Modal::ConfirmNodeUpgrade(shown)) if offer.as_ref()!=Some(shown)) {
                        self.dismiss();
                        self.note("可用更新已改变，请重新核对");
                    }
                    self.view.node_offer = offer;
                    self.main.targets.clear();
                }
            }
            Event::NodeUpgradeResult(accepted) => {
                self.note(if accepted { "节点已接受更新，重启后将自动重连" }
                    else { "未确认节点更新，请重新连接后再试" });
            }
            Event::Online(r) => {
                self.view.apply_roster(r);
                if !self.view.admin() || !self.view.roster.node_updates {
                    self.view.node_offer = None;
                    if matches!(self.view.modal, Some(Modal::ConfirmNodeUpgrade(_))) { self.dismiss(); }
                }
                if !self.view.admin() {
                    self.dismiss_admin("当前设备已没有管理权限");
                }
                self.auto_logs();
                if matches!(&self.view.modal,Some(Modal::Connect(p)|Modal::Network(p)) if self.view.peer(p.id).is_none())
                    || matches!(&self.view.modal,Some(Modal::Network(p)) if self.view.pair_choice(p.id).is_some())
                {
                    self.dismiss();
                }
                let n = self.view.roster.peers.len() + self.view.roster.pending.len();
                if self.view.modal == Some(Modal::Members) {
                    let count = self.view.roster.peers.len() + self.view.roster.offline.len();
                    self.view.page_no = self.view.page_no.min(count.saturating_sub(1) / 5);
                } else {
                    self.view.page_no = self
                        .view
                        .page_no
                        .min(n.saturating_sub(1) / self.view.capacity());
                }
            }
            Event::Network(label) => self.view.network = label,
            Event::Direct(_) => {}
            Event::NodeRtt(ms) => self.view.ping = Some(ms),
            Event::Reachability { ipv6, udp, varies } => {
                self.view.connectivity = Some((ipv6, udp, varies))
            }
            Event::PeerRtt(id, rtt) => self.view.peer_rtt(id, rtt),
            Event::Mesh(id, stage) => {
                self.view.mesh_stage(id, stage);
            }
            Event::Hardware(gpu, mode, driver) => {
                self.view.gpu = gpu;
                self.view.mode = mode;
                self.view.driver = driver;
            }
            Event::Calibration(key, result) => {
                self.view.audio_testing = false;
                if audio::default_device().ok().as_deref() != Some(&key) {
                    self.note("输出设备已更换，请重新检测");
                } else if let Some(reverse) = result {
                    self.change_flip(reverse);
                    self.note(if reverse {
                        "检测到发送声道反向，已为当前设备开启校正"
                    } else {
                        "左右声道正常，无需发送校正"
                    });
                } else {
                    self.note("测试音不够清晰，请暂停其他声音后重试");
                }
            }
            Event::Offline => {
                self.view.node_offer = None;
                self.dismiss_admin("节点已断开，重连后请重新核对设置");
                self.view.connectivity = None;
                self.view.delays.clear();
                self.view.mesh.clear();
                self.view.status = Status::Offline;
                self.view.ping = None;
                self.view.roster = Default::default();
                self.queued = false;
                if matches!(self.view.modal, Some(Modal::Connect(_) | Modal::Network(_))) {
                    self.dismiss();
                }
                if self.view.modal == Some(Modal::Upgrade) && !crate::net::PORTABLE {
                    self.dismiss();
                }
            }
            Event::Connecting => {
                self.dismiss_admin("正在重新连接，稍后请重新核对设置");
                self.view.status = Status::Starting;
            }
            Event::LanOffer(link) => {
                self.queued = false;
                if self.view.tunnel.is_some()
                    || self.view.dialog()
                    || self.view.update.progress.is_some()
                    || self.view.audio_testing
                    || self
                        .view
                        .session
                        .as_ref()
                        .is_some_and(|s| s.link.peer.id != link.device.id || !s.active())
                {
                    link.stop();
                    return;
                }
                let incoming = link.incoming;
                self.view.tunnel = Some(lan::Network {
                    link,
                    stage: lan::Stage::Await,
                });
                self.windows.hotkeys(self.view.active(), true);
                if !self.windows.emergency {
                    self.note("紧急快捷键已被占用，可在主窗口断开");
                }
                self.view.page = Page::Home;
                if incoming {
                    self.view.modal = Some(Modal::LanIncoming);
                    self.resume();
                }
            }
            Event::LanStage(id, stage) => {
                if let Some(t) = self.view.tunnel.as_mut().filter(|t| t.link.id == id) {
                    t.stage = stage;
                }
            }
            Event::LanEnd(id, msg) => {
                if self.view.tunnel.as_ref().is_some_and(|t| t.link.id == id) {
                    self.view.tunnel = None;
                    self.windows.hotkeys(self.view.active(), self.view.linked());
                    if self.view.modal == Some(Modal::LanIncoming) {
                        self.dismiss();
                    }
                    self.note(&msg);
                    unsafe {
                        SetTimer(self.windows.main, TIMER_INSTALL, 5000, None);
                    }
                }
            }
            Event::Offer(link) => {
                self.queued = false;
                self.view.nearby = false;
                self.view.finding = None;
                if self.view.session.is_some()
                    || self.view.audio_testing
                    || self.view.update.progress.is_some()
                    || self.view.tunnel.as_ref().is_some_and(|t| {
                        t.link.device.id != link.peer.id || !matches!(t.stage, lan::Stage::Up(..))
                    })
                {
                    link.issue(Action::End);
                    return;
                }
                self.dismiss();
                self.view.page = Page::Home;
                self.view.local_access = self.view.prefs.access;
                let phase = if link.incoming {
                    Phase::Ringing
                } else {
                    Phase::Calling
                };
                self.view.session = Some(Session {
                    link,
                    phase,
                    metrics: Default::default(),
                    access: self.view.prefs.access,
                    since: Instant::now(),
                });
                self.view.note.clear();
                if phase == Phase::Ringing {
                    self.resume();
                }
            }
            Event::Finding(id, status) => {
                if self.view.session.as_ref().is_some_and(|s| s.link.id == id && s.phase == Phase::Calling) {
                    self.view.finding = Some(status);
                }
            }
            Event::Established(id, access) => {
                let Some(session) = self
                    .view
                    .session
                    .as_mut()
                    .filter(|s| s.link.id == id && !s.link.guard.stopped())
                else {
                    return;
                };
                session.access = access;
                session.since = Instant::now();
                session.phase = Phase::Running;
                self.view.finding = None;
                let host = session.link.hosting;
                let hwnd = if host {
                    0
                } else {
                    self.windows.player as isize
                };
                // A host must protect the main window before the encoder starts.
                if host && !platform::protect_window(self.windows.main) {
                    self.stop();
                    self.note("Windows 无法保护本机窗口，已取消共享");
                    return;
                }
                self.bubbles.host = host;
                session.link.issue(Action::Ready(hwnd));
                self.windows.host = host;
                if !host {
                    self.player.open(&self.view);
                } else {
                    unsafe {
                        if access.keyboard || access.mouse {
                            PostMessageW(self.windows.main, tray::HIDE_HOST, 0, 0);
                        }
                    }
                }
                self.windows.hotkeys(true, self.view.lan_active());
                if !self.windows.emergency {
                    self.note("紧急快捷键已被占用，可在主窗口断开");
                }
                if !self.windows.escape_ok {
                    self.note("Ctrl + Esc 不可用，请用快捷菜单断开");
                }
                if host && (!self.windows.ctrl_hotkey || !self.windows.quick_key) {
                    self.note("快捷键被占用，请用串流页打开聊天和菜单");
                }
            }
            Event::End(id, reason) => {
                if self.view.session.as_ref().is_some_and(|s| s.link.id != id) {
                    return;
                }
                self.view.nearby = false;
                self.queued = false;
                self.hide_chat(false);
                self.player.close(&self.view);
                self.windows.hotkeys(false, self.view.lan_active());
                self.bubbles.host = false;
                self.windows.host = false;
                self.windows.release_line();
                unsafe {
                    SetWindowDisplayAffinity(self.windows.main, WDA_NONE);
                    self.bubbles.clear(self.windows.main);
                }
                self.peer_typing(false);
                self.view.chat = Convo::default();
                self.view.session = None;
                self.dismiss();
                self.view.page = Page::Home;
                if self.minimized() {
                    self.resume();
                }
                if let Some((d, h, a)) = self.switch.take() {
                    self.connect(d, h, a);
                } else {
                    self.note(&reason);
                    self.auto_update();
                    self.reclaim_later(1750);
                }
            }
            Event::Access(id, access) => {
                if let Some(s) = self.view.session.as_mut().filter(|s| s.link.id == id) {
                    s.access = access;
                    if self.view.chat.open {
                        invalidate(self.windows.chat);
                        if self.view.chat.quick() {
                            invalidate(self.windows.quick);
                        }
                    }
                    if !s.link.hosting {
                        self.player.title(&self.view);
                        self.player.focus_change(&self.view, true);
                    }
                }
            }
            Event::Stats(id, metrics) => {
                self.sync_host_edit();
                if let Some(s) = self.view.session.as_mut().filter(|s| s.link.id == id) {
                    s.metrics = metrics;
                    // WM_ACTIVATE can precede a foreground change. A player
                    // used only with a controller gets no mouse events to
                    // repair a stale focus bit; use the existing UI tick.
                    if !s.link.hosting && s.active() {
                        self.player.reconcile(&self.view);
                    }
                    if self.view.chat.quick() {
                        invalidate(self.windows.quick);
                    }
                }
            }
            Event::Typing(id, active) => {
                if self
                    .view
                    .session
                    .as_ref()
                    .is_some_and(|s| s.link.id == id && s.active())
                {
                    self.peer_typing(active);
                }
            }
            Event::Chat(id, text) => {
                if self
                    .view
                    .session
                    .as_ref()
                    .is_some_and(|s| s.link.id == id && s.active())
                {
                    self.peer_typing(false);
                    let chatting = self.view.chat.chatting();
                    if !chatting
                        && !self.view.prefs.quiet_chat
                        && self
                            .last_chime
                            .is_none_or(|at| at.elapsed().as_millis() >= 500)
                    {
                        self.last_chime = Some(Instant::now());
                        #[cfg(not(test))]
                        audio::bubble(false);
                    }
                    if !chatting
                        && self
                            .bubbles
                            .push(self.windows.main, text.clone(), self.animations)
                    {
                        self.wake_animation();
                    }
                    self.view.chat.push(text, false);
                    if self.view.chat.open {
                        invalidate(self.windows.chat);
                        if self.view.chat.quick() {
                            invalidate(self.windows.quick);
                        }
                        self.paint_overlay |= chatting;
                    }
                }
            }
            Event::Alert(s) => {
                self.queued = false;
                self.note(&s);
            }
            Event::Update(pkg) => {
                if self.view.update.progress.is_some() && crate::net::PORTABLE && !cfg!(test)
                    && self.view.update.offered.as_ref().is_some_and(|s| s.update.build <= pkg.update.build)
                {
                    // Keep the user's in-flight approval bound to that exact release.
                    // The next check will pick up any newer release.
                    return;
                }
                let previous = self.view.update.offered.as_ref().map(|s| s.update.build);
                if previous.is_some_and(|id| id > pkg.update.build) {
                    return;
                }
                if previous != Some(pkg.update.build) {
                    self.view.update = UpdateState::default();
                }
                self.view.update.progress = None;
                self.view.update.offered = Some(pkg);
                if self.view.modal == Some(Modal::Downloading) {
                    self.dismiss();
                }
                unsafe {
                    SetTimer(self.windows.main, TIMER_INSTALL, 700, None);
                }
            }
            Event::DownloadDeferred => {
                self.view.update.progress = None;
                if self.view.modal == Some(Modal::Downloading) { self.dismiss(); }
                unsafe { SetTimer(self.windows.main, TIMER_INSTALL, 5000, None); }
            }
            Event::Downloading(p) => self.view.update.progress = Some(p),
            Event::Staged(staged, manual) => {
                self.view.update.progress = None;
                self.view.update.offered = Some(staged.package.clone());
                self.view.update.staged = Some(staged);
                if self.view.modal == Some(Modal::Downloading) {
                    self.dismiss();
                }
                if !self.view.busy()
                    && (manual || !self.view.linked())
                    && !self.queued
                    && !self.view.dialog()
                {
                    self.update(manual);
                } else {
                    unsafe {
                        SetTimer(self.windows.main, TIMER_INSTALL, 1500, None);
                    }
                }
            }
            Event::UpdateError(failure) => {
                self.view.update.failure = Some(failure);
                self.view.update.progress = None;
                if self.view.modal == Some(Modal::Downloading) {
                    self.dismiss();
                }
                self.auto_update();
                if self.view.modal != Some(Modal::Upgrade) && !self.minimized() {
                    self.note(&failure.message());
                }
            }
        }
        if linked != self.view.lan_active() {
            self.windows
                .hotkeys(self.view.active(), self.view.lan_active());
            if self.view.lan_active() && !self.windows.emergency {
                self.note("紧急快捷键已被占用，可在设置中关闭自动组网");
            }
        }
        if finished {
            self.scan_logs();
        }
    }
}
