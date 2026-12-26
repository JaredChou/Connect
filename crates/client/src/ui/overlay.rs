//! The in-session surfaces have independent hit testing and never depend on the settings page.
use super::{
    art::*,
    canvas::*,
    render::{CHAT_FIELD, Paint},
    state::*,
};
use crate::haptics::Mode;
const SURFACE: u32 = 0xff181818;
const PANEL: u32 = 0xff2b2b2b;
const DIVIDER: u32 = 0xff393939;
const SECONDARY: u32 = 0xffb8b8b8;
const PURPLE: u32 = 0xff7844e6;
const LIGHT: u32 = 0xffc4a6ff;
const LILAC: u32 = 0xff9665ff;
const RIM: u32 = 0xff704caa;
const PRESS: u32 = 0xff434343;
const INPUT: u32 = 0xff262626;
pub const EDIT_RGB: u32 = 0x00262626;
impl Paint<'_> {
    fn surface(&mut self, w: i32, h: i32) {
        self.t.targets.clear();
        self.c.rect(Box2(0, 0, w, h), SURFACE);
        self.c.border(
            Box2(1, 1, w - 2, h - 2),
            16,
            0xff986aff,
            1. / self.c.scale.max(1.),
        );
    }
    fn interact(&mut self, r: Box2, tap: Tap, base: u32, hot: u32) -> u32 {
        self.t.targets.push((r, tap));
        if self.t.down == Some(tap) {
            return mix(hot, WHITE, 0.11);
        }
        let f = if self.t.hover == Some(tap) {
            self.t.hover_at.map_or(1., |a| smooth(a, 100))
        } else {
            0.
        };
        mix(base, hot, f)
    }
    fn control(&mut self, x: i32, y: i32, glyph: Icon, tap: Tap) {
        let r = Box2(x, y, 34, 34);
        let fill = self.interact(r, tap, SURFACE, DIVIDER);
        self.c.round(r, 10, fill);
        icon(
            self.c,
            glyph,
            x + 6,
            y + 6,
            if self.t.hover == Some(tap) {
                WHITE
            } else {
                SECONDARY
            },
        );
    }
    fn profile(&self, name: &str, x: i32, y: i32, d: i32) {
        let c = self.c;
        c.round(Box2(x, y, d, d), 12, 0xff363636);
        c.center(
            Box2(x, y - 1, d, d),
            &name.chars().take(1).collect::<String>(),
            16,
            true,
            0xfffafafa,
        );
        c.circle(x + d - 3, y + d - 3, 6, SURFACE);
        c.circle(x + d - 3, y + d - 3, 4, 0xff61e3ad);
    }
    pub fn chat(&mut self, kind: Popup) -> i32 {
        let v = self.v;
        let c = self.c;
        let (w, h) = kind.size();
        self.surface(w, h);
        let Some(session) = &v.session else { return 0 };
        match kind {
            Popup::Quick => {
                self.quick(session);
                return 0;
            }
            Popup::Disconnect => {
                self.disconnect(session);
                return 0;
            }
            Popup::Chat => {}
        }
        self.profile(&session.link.peer.name, 18, 15, 36);
        c.text(
            Box2(66, if v.chat.typing { 6 } else { 14 }, CW - 167, 34),
            &session.link.peer.name,
            16,
            true,
            WHITE,
        );
        if v.chat.typing {
            c.text(
                Box2(66, 34, CW - 167, 22),
                "对方正在输入…",
                14,
                false,
                LIGHT,
            );
        }
        self.control(CW - 90, 16, Icon::Sliders, Tap::Quick);
        self.control(CW - 51, 16, Icon::Close, Tap::CloseChat);
        c.rect(Box2(18, 65, CW - 36, 1), DIVIDER);
        let host = session.link.hosting;
        let bar = if host && !v.chat.draft.spelling.is_empty() {
            80
        } else {
            0
        };
        let viewport = Box2(3, 67, CW - 6, CH - 145 - bar);
        let height = 14 + v.chat.entries.iter().map(|e| e.size(c).1 + 12).sum::<i32>();
        if v.chat.entries.is_empty() {
            c.round(Box2(CW / 2 - 24, 159, 48, 48), 16, 0xff323232);
            icon(c, Icon::Chat, CW / 2 - 11, 172, LIGHT);
            c.center(Box2(9, 218, CW - 18, 28), "发条消息吧", 15, true, SECONDARY);
        }
        let max = (height - viewport.3).max(0);
        let mut y = viewport.1 + viewport.3 - 13 + v.chat.scroll.min(max);
        c.clip(viewport);
        for e in v.chat.entries.iter().rev() {
            let (w, h) = e.size(c);
            y -= h;
            if y + h < viewport.1 {
                break;
            }
            if y <= viewport.1 + viewport.3 {
                let x = if e.from_me { CW - 18 - w } else { 18 };
                let r = Box2(x, y, w, h);
                c.round(r, 16, if e.from_me { PURPLE } else { PANEL });
                if !e.from_me {
                    c.border(r, 16, 0xff9666dd, 1. / c.scale.max(1.));
                }
                c.wrapped(
                    Box2(x + 12, y + 3, w - 24, h - 6),
                    &e.text,
                    CHAT_FONT,
                    WHITE,
                );
            }
            y -= 12;
        }
        c.reset();
        if v.chat.scroll > 0 {
            let r = Box2(CW / 2 - 56, CH - 118 - bar, 112, 30);
            let fill = self.interact(r, Tap::Follow, PRESS, PURPLE);
            c.round(r, 15, fill);
            c.center(
                r,
                &if v.chat.unread > 0 {
                    format!("{} 条新消息", v.chat.unread)
                } else {
                    "回到最新".into()
                },
                13,
                true,
                WHITE,
            );
        }
        c.round(CHAT_FIELD, 13, INPUT);
        c.border(CHAT_FIELD, 13, DIVIDER, 1. / c.scale.max(1.));
        if host {
            self.host_field();
        }
        #[cfg(test)]
        if !host {
            c.text(
                Box2(32, CH - 61, CW - 110, 39),
                "输入消息",
                CHAT_FONT,
                false,
                SECONDARY,
            );
        }
        let r = Box2(CW - 57, CH - 58, 34, 34);
        let fill = self.interact(r, Tap::Send, PURPLE, LILAC);
        c.round(r, 10, fill);
        icon(c, Icon::Send, r.0 + 6, r.1 + 6, WHITE);
        max
    }
    fn host_field(&mut self) {
        use super::host_chat::PAGE;
        let c = self.c;
        let d = &self.v.chat.draft;
        let y = CHAT_FIELD.1;
        let lang = Box2(24, y + 9, 30, 30);
        self.t.targets.push((lang, Tap::Language));
        c.round(lang, 9, 0xff383838);
        c.center(lang, if d.english { "英" } else { "中" }, 14, true, LIGHT);
        let field = Box2(63, y + 5, CW - 126, 38);
        if d.paused {
            c.text(field, "已暂停输入 · 回到原窗口继续", 14, false, SECONDARY);
            return;
        }
        if d.text.is_empty() {
            c.text(field, "输入消息", CHAT_FONT, false, SECONDARY);
        } else {
            let prefix = &d.text[..d.caret];
            let left = if prefix.is_empty() {
                0
            } else {
                (c.measure(prefix, CHAT_FONT, 12000).0 - 4).max(0)
            };
            let x = field.0 - (left - field.2 + 7).max(0);
            c.clip(field);
            if d.selected {
                c.round(
                    Box2(x, y + 9, c.measure(&d.text, CHAT_FONT, 12000).0, 30),
                    5,
                    PURPLE,
                );
            }
            c.text(Box2(x, y + 5, 12000, 38), &d.text, CHAT_FONT, false, WHITE);
            c.rect(Box2(x + left + 2, y + 13, 1, 22), LIGHT);
            c.reset();
        }
        if d.spelling.is_empty() {
            return;
        }
        let top = y - 79;
        let panel = Box2(16, top, CW - 32, 72);
        c.round(panel, 12, PANEL);
        c.border(panel, 12, RIM, 1. / c.scale.max(1.));
        c.text(Box2(29, top + 3, 255, 28), &d.spelling, 15, false, LIGHT);
        if d.words.len() > PAGE {
            c.right(
                Box2(CW - 100, top + 4, 70, 25),
                &format!("{} / {}", d.page / PAGE + 1, d.words.len().div_ceil(PAGE)),
                12,
                false,
                SECONDARY,
            );
        }
        if d.words.is_empty() {
            c.text(
                Box2(29, top + 31, 300, 33),
                if d.pending {
                    "…"
                } else {
                    "回车保留原文"
                },
                15,
                false,
                SECONDARY,
            );
            return;
        }
        let n = (d.words.len() - d.page).min(PAGE);
        let mut x = 23;
        for (i, word) in d.words.iter().skip(d.page).take(n).enumerate() {
            let max = CW - 23 - x - 56 * (n - i - 1) as i32;
            let w = (c.measure(word, 16, 800).0 + 33).clamp(56, max);
            let r = Box2(x, top + 32, w, 33);
            self.t.targets.push((r, Tap::PickCandidate(i)));
            if i == 0 {
                c.round(r, 9, PURPLE);
            }
            c.text(
                Box2(x + 7, r.1, 15, 33),
                &(i + 1).to_string(),
                12,
                false,
                if i == 0 { WHITE } else { LIGHT },
            );
            c.text(Box2(x + 21, r.1, w - 23, 33), word, 16, false, WHITE);
            x += w;
        }
    }
    fn chip(&mut self, r: Box2, g: Icon, name: &str, tap: Tap, on: bool, available: bool) {
        let c = self.c;
        let fill = if available {
            self.interact(r, tap, if on { 0xff353535 } else { PANEL }, PRESS)
        } else {
            PANEL
        };
        c.round(r, 12, fill);
        let tint = if on { LIGHT } else { SECONDARY };
        icon(c, g, r.0 + 13, r.1 + r.3 / 2 - 11, tint);
        c.text(
            Box2(r.0 + 44, r.1, r.2 - 51, r.3),
            name,
            14,
            true,
            if available { WHITE } else { SECONDARY },
        );
        if on && matches!(tap, Tap::Pointer | Tap::Fullscreen) {
            c.circle(r.0 + r.2 - 14, r.1 + 13, 3, LILAC);
        }
    }
    fn row<const N: usize>(
        &mut self,
        y: i32,
        glyph: Icon,
        title: &str,
        items: [(&str, Tap, bool); N],
    ) {
        let c = self.c;
        icon(c, glyph, 20, y, LIGHT);
        c.text(Box2(51, y - 3, 230, 27), title, 13, true, 0xffe7e7e7);
        let b = Box2(18, y + 28, QW - 36, 36);
        c.round(b, 10, PANEL);
        for (i, (label, tap, active)) in items.into_iter().enumerate() {
            let edge = |i: usize| b.0 + 3 + (b.2 - 6) * i as i32 / N as i32;
            let r = Box2(edge(i), b.1 + 3, edge(i + 1) - edge(i), b.3 - 6);
            let fill = self.interact(
                r,
                tap,
                if active { PURPLE } else { PANEL },
                if active { 0xff8653ed } else { DIVIDER },
            );
            c.round(r, 8, fill);
            c.center(
                r,
                label,
                13,
                active,
                if active { WHITE } else { 0xffcecece },
            );
        }
    }
    fn quick(&mut self, s: &Session) {
        let v = self.v;
        let c = self.c;
        c.text(Box2(19, 12, 125, 36), "快捷菜单", 17, true, WHITE);
        let m = s.metrics;
        if m.rtt > 0 {
            let tone = if m.rtt < 55 { 0xff70e7ba } else { 0xffffca89 };
            for j in 0..3 {
                c.round(Box2(148 + j * 5, 34 - j * 4, 3, 4 + j * 4), 1, tone);
            }
            c.text(
                Box2(169, 13, 133, 36),
                &format!(
                    "{}  {} ms",
                    if m.route == crate::net::Route::Lan {
                        "内网 UDP"
                    } else if m.route.udp_direct() {
                        "UDP 直连"
                    } else {
                        m.route.label()
                    },
                    m.rtt
                ),
                13,
                false,
                tone,
            );
        }
        self.control(QW - 50, 13, Icon::Close, Tap::CloseQuick);
        if s.link.hosting {
            c.text(Box2(19, 60, 307, 26), "本次共享权限", 14, true, SECONDARY);
            for (i, (g, name)) in [
                (Icon::Sound, "声音"),
                (Icon::Keyboard, "键盘"),
                (Icon::Mouse, "鼠标"),
                (Icon::Pad, "手柄"),
            ]
            .into_iter()
            .enumerate()
            {
                let r = Box2(18 + (i as i32 % 2) * 164, 94 + (i as i32 / 2) * 64, 154, 54);
                let on = s.access.list()[i];
                self.chip(r, g, name, Tap::LiveAccess(i), on, true);
                let pos = if on {
                    self.t.step(Tap::LiveAccess(i))
                } else {
                    1. - self.t.step(Tap::LiveAccess(i))
                };
                c.round(
                    Box2(r.0 + 104, r.1 + 18, 33, 18),
                    9,
                    mix(0xff575757, PURPLE, pos),
                );
                c.circle(r.0 + 113 + (pos * 15.).round() as i32, r.1 + 27, 7, WHITE);
            }
            let on = !v.prefs.feedback.no_share;
            let r = Box2(18, 222, QW - 36, 44);
            self.chip(
                r,
                Icon::Sliders,
                "共享增强震动",
                Tap::ShareEffects,
                on,
                true,
            );
            c.right(
                Box2(201, 222, 109, 44),
                if !on {
                    "已关闭"
                } else if let Some(label) = crate::pads::health::label(m.pad_status)
                    && s.access.sound
                    && s.access.pads
                {
                    label
                } else if s.access.sound && s.access.pads {
                    "已开启"
                } else {
                    "需要声音和手柄"
                },
                13,
                false,
                LIGHT,
            );
            if let Some(f) = m.format {
                c.center(
                    Box2(18, 363, QW - 36, 31),
                    &format!("{}p      {} FPS", f.height, m.fps),
                    14,
                    false,
                    SECONDARY,
                );
            }
        } else {
            self.chip(
                Box2(18, 59, 154, 49),
                Icon::Expand,
                if v.chat.fullscreen {
                    "全屏模式"
                } else {
                    "窗口模式"
                },
                Tap::Fullscreen,
                v.chat.fullscreen,
                true,
            );
            self.chip(
                Box2(182, 59, 154, 49),
                Icon::Mouse,
                if !s.access.mouse {
                    "仅观看"
                } else if v.chat.relative {
                    "游戏鼠标"
                } else {
                    "桌面鼠标"
                },
                Tap::Pointer,
                v.chat.relative && s.access.mouse,
                s.access.mouse,
            );
            let q = v.prefs.settings;
            self.row(
                124,
                Icon::Monitor,
                "分辨率",
                [
                    (0, "自动"),
                    (720, "720p"),
                    (1080, "1080p"),
                    (1440, "1440p"),
                    (2160, "4K"),
                ]
                .map(|(n, l)| (l, Tap::Res(n), n == q.height)),
            );
            if let Some(f) = m.format {
                c.right(
                    Box2(111, 121, QW - 130, 27),
                    &format!("接收 {} × {}", f.width, f.height),
                    12,
                    false,
                    SECONDARY,
                );
            }
            self.row(
                199,
                Icon::Speed,
                "帧率",
                [
                    (0, "自动"),
                    (30, "30"),
                    (60, "60"),
                    (90, "90"),
                    (120, "120"),
                    (144, "144"),
                ]
                .map(|(n, l)| (l, Tap::Fps(n), n == q.fps)),
            );
            self.row(
                349,
                Icon::Pad,
                "手柄震动",
                [
                    (Mode::Off, "关闭"),
                    (Mode::Standard, "仅游戏"),
                    (Mode::Auto, "跟随主机"),
                ]
                .map(|(n, l)| (l, Tap::Feedback(n), v.prefs.feedback.mode == n)),
            );
        }
        self.row(
            274,
            Icon::Speed,
            "码率上限",
            [
                (0, "自动"),
                (5, "5"),
                (10, "10"),
                (15, "15"),
                (25, "25"),
                (40, "40"),
                (60, "60"),
                (80, "80"),
                (100, "100"),
            ]
            .map(|(n, l)| (l, Tap::Rate(n), n == v.prefs.settings.mbps)),
        );
        if let Some(f) = m.format {
            c.right(
                Box2(111, 271, QW - 130, 27),
                &format!(
                    "目标 {:.1}  ·  实际 {:.1} Mbps",
                    f.kbps as f32 / 1000.,
                    m.kbps as f32 / 1000.
                ),
                12,
                false,
                SECONDARY,
            );
        }
        for (j, g, title, tap, fill, tint) in [
            (
                0,
                Icon::Chat,
                if v.chat.typing {
                    "输入中…"
                } else {
                    "聊天"
                },
                Tap::Chat,
                PANEL,
                WHITE,
            ),
            (1, Icon::Power, "断开", Tap::AskEnd, 0xff2b2b2b, 0xffffa3b0),
        ] {
            let r = Box2(18 + j * 164, QH - 58, 154, 41);
            let fill = self.interact(r, tap, fill, if j == 0 { PRESS } else { 0xff3e3434 });
            c.round(r, 11, fill);
            icon(c, g, r.0 + 44, r.1 + 10, tint);
            c.text(Box2(r.0 + 76, r.1, 65, r.3), title, 14, true, tint);
        }
        if v.chat.unread > 0 {
            c.circle(151, QH - 43, 4, LILAC);
        }
    }
    fn disconnect(&mut self, s: &Session) {
        let c = self.c;
        c.round(Box2(22, 24, 44, 44), 14, 0xff323232);
        icon(c, Icon::Power, 33, 35, LIGHT);
        c.text(Box2(80, 19, 246, 30), "断开这次串流？", 18, true, WHITE);
        c.text(
            Box2(80, 50, 246, 23),
            &s.link.peer.name,
            14,
            false,
            SECONDARY,
        );
        let left = Box2(22, 102, 117, 44);
        let right = Box2(149, 102, DW - 171, 44);
        let fill = self.interact(left, Tap::CloseChat, PANEL, DIVIDER);
        c.round(left, 12, fill);
        c.center(left, "继续串流", 14, true, WHITE);
        let fill = self.interact(right, Tap::End, PURPLE, 0xff8959f0);
        c.round(right, 12, fill);
        c.text(Box2(169, 102, 67, 44), "确认断开", 14, true, WHITE);
        c.round(Box2(242, 112, 76, 24), 7, 0x25ffffff);
        c.center(Box2(242, 112, 76, 24), "Ctrl + Esc", 12, true, WHITE);
    }
    pub fn toast(&mut self, message: &str, mine: bool, w: i32, h: i32) {
        let c = self.c;
        let r = Box2(0, 0, w, h);
        c.rect(r, if mine { PURPLE } else { PANEL });
        if !mine {
            c.border(
                Box2(1, 1, w - 2, h - 2),
                TOAST_RADIUS,
                0xff986aff,
                1. / c.scale.max(1.),
            );
        }
        c.wrapped(
            Box2(TOAST_INSET, 4, w - 2 * TOAST_INSET, h - 8),
            message,
            TOAST_FONT,
            WHITE,
        );
    }
}
