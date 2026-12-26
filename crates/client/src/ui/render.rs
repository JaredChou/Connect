use super::{art::*, canvas::*, state::*};
use crate::{input, lan::Stage, model::*, quality};
use connect_link::Device;

pub const EDIT_FIELD: Box2 = Box2(278, 275, 344, 46);
pub const CHAT_FIELD: Box2 = Box2(16, CH - 65, CW - 32, 48);
const L: i32 = 36;
pub struct Paint<'a> {
    pub c: &'a Canvas,
    pub t: &'a mut Touch,
    pub v: &'a View,
}
#[derive(PartialEq, Copy, Clone)]
enum Style {
    Primary,
    Light,
    Plain,
    Dark,
    Danger,
    Quiet,
}
use Style::*;
fn dot(c: &Canvas, x: i32, y: i32, on: bool) {
    c.circle(x, y, 4, if on { SUCCESS } else { 0xffb7bcd0 });
}
fn peer_line(p: &Device) -> String {
    format!("{}   ·   {}", p.computer, p.badge())
}
fn member_ip(member: &connect_link::Member) -> String {
    member
        .host
        .and_then(|h| connect_link::private_ip(crate::net::owner(), h))
        .map_or_else(|| "未分配".to_owned(), |ip| ip.to_string())
}
pub fn scrollbar(v: &View) -> (i32, i32) {
    let track = v.height - START - 14;
    let bar = (track * (v.height - START) / v.content()).clamp(40, track);
    let dy = (track - bar) * v.offset / v.limit().max(1);
    (START + 7 + dy, bar)
}
impl Paint<'_> {
    fn hit(&mut self, r: Box2, tap: Tap) -> bool {
        let mut h = r;
        if self.v.page == Page::Settings
            && !self.v.dialog()
            && self.v.first == false
            && !matches!(
                tap,
                Tap::Min
                    | Tap::Theme(_)
                    | Tap::Close
                    | Tap::Go(_)
                    | Tap::Jump(_)
                    | Tap::Send
                    | Tap::CloseChat
                    | Tap::Follow
            )
        {
            let a = h.1.max(START);
            let b = (h.1 + h.3).min(self.v.height);
            if b <= a {
                return false;
            }
            h.1 = a;
            h.3 = b - a;
        }
        self.t.targets.push((h, tap));
        self.t.hover == Some(tap)
    }
    fn card(&self, r: Box2) {
        self.c.round(r.offset(0, 2), 14, 0x050f1436);
        self.c.round(r, 14, WHITE);
        self.c.border(r, 14, LINE, 1.);
    }
    fn peer_ip(&mut self, peer: &Device, r: Box2) {
        let Some(ip) = self.v.ip(peer.id) else {
            return;
        };
        let over = self.hit(r, Tap::Copy(peer.id));
        let c = self.c;
        c.round(r, 7, if over { 0xffe0e5ff } else { TINT });
        c.center(
            Box2(r.0 + 2, r.1, r.2 - 31, r.3),
            &ip.to_string(),
            13,
            true,
            ACCENT,
        );
        icon(c, Icon::Copy, r.0 + r.2 - 27, r.1 + (r.3 - 22) / 2, ACCENT);
    }
    fn button(&mut self, r: Box2, text: &str, tap: Tap, style: Style) {
        let c = self.c;
        let over = self.hit(r, tap);
        let pressed = self.t.down == Some(tap);
        let (fill, hover, label) = match style {
            Primary => (ACCENT, 0xff3044d1, WHITE),
            Dark => (DARK, 0xff363a60, WHITE),
            Light => (TINT, 0xffdce4ff, ACCENT),
            Plain => (WHITE, SOFT, INK),
            Danger => (CORAL, 0xfff9dfe1, RED),
            Quiet => (0, SOFT, MUTED),
        };
        let r = if pressed { r.offset(0, 1) } else { r };
        let alpha = if over {
            self.t.hover_at.map_or(1., |a| smooth(a, 110))
        } else {
            0.
        };
        if over || fill != 0 {
            c.round_blend(r, 9, fill, hover, alpha);
        }
        if style == Plain {
            c.border(r, 9, LINE, 1.);
        }
        c.center(
            r,
            text,
            if r.3 >= 41 { 14 } else { 13 },
            style == Primary || style == Dark,
            label,
        );
    }
    fn glyph(&mut self, r: Box2, i: Icon, tap: Tap, col: u32) {
        if self.hit(r, tap) {
            self.c
                .round(r, 7, if tap == Tap::Close { CORAL } else { SOFT });
        }
        icon(self.c, i, r.0 + r.2 / 2 - 11, r.1 + r.3 / 2 - 11, col);
    }
    fn switch(&mut self, x: i32, y: i32, on: bool, tap: Tap) {
        let r = Box2(x, y, 40, 23);
        let over = self.hit(r.inset(-6), tap);
        let c = self.c;
        let phase = self.t.step(tap);
        let amount = if on { phase } else { 1. - phase };
        c.round_blend(
            r,
            12,
            if over { 0xffadb3c9 } else { 0xffc5cad9 },
            if over { 0xff3547da } else { ACCENT },
            amount,
        );
        let pos = x + 12 + (16. * amount).round() as i32;
        c.circle(pos, y + 12, 9, 0x25061c40);
        c.circle_rgb(pos, y + 11, 9, WHITE);
    }
    fn segment(&mut self, r: Box2, items: impl IntoIterator<Item = (String, Tap, bool)>) {
        let items: Vec<_> = items.into_iter().collect();
        let n = items.len() as i32;
        let c = self.c;
        c.round(r, 10, SOFT);
        if let Some((j, (_, tap, _))) = items.iter().enumerate().find(|(_, (_, _, a))| *a) {
            let index = j as i32;
            let start = r.0 + 3;
            let pos = |idx: i32| start + (r.2 - 6) * idx / n;
            let old = self
                .t
                .previous
                .and_then(|from| items.iter().position(|(_, t, _)| *t == from))
                .map_or(index, |x| x as i32);
            let phase = self.t.step(*tap);
            let left = pos(old) + ((pos(index) - pos(old)) as f32 * phase).round() as i32;
            let b = Box2(left, r.1 + 3, pos(index + 1) - pos(index), r.3 - 6);
            c.round(b.offset(0, 1), 8, 0x150f153a);
            c.round(b, 8, WHITE);
            c.border(b, 8, 0xffe0e4ec, 1.);
        }
        for (j, (text, tap, active)) in items.into_iter().enumerate() {
            let j = j as i32;
            let x = r.0 + 3 + (r.2 - 6) * j / n;
            let w = r.0 + 3 + (r.2 - 6) * (j + 1) / n - x;
            let a = Box2(x, r.1 + 3, w, r.3 - 6);
            let hover = self.hit(a, tap);
            if !active && hover {
                c.round(a, 8, 0x90ffffff);
            }
            c.center(
                a,
                &text,
                if n > 8 { 12 } else { 13 },
                active,
                if active {
                    ACCENT
                } else if hover {
                    INK
                } else {
                    MUTED
                },
            );
        }
    }
    fn stat(&self, x: i32, y: i32, w: i32, label: &str, value: &str) {
        let c = self.c;
        c.text(Box2(x, y, w, 19), label, 12, false, MUTED);
        c.text(Box2(x, y + 24, w, 31), value, 20, true, INK);
    }
    fn theme_buttons(&mut self, x: i32, y: i32) {
        let c = self.c;
        let t = self.v.theme.level;
        let day = Box2(x, y, 34, 32);
        let night = day.offset(35, 0);
        let row = Box2(x - 2, y - 1, 73, 34);
        let day_over = self.hit(day, Tap::Theme(false));
        let night_over = self.hit(night, Tap::Theme(true));
        c.round(row, 16, SOFT);
        let knob = Box2(x + 1 + (35. * t).round() as i32, y + 1, 32, 30);
        c.round(knob.offset(0, 1), 15, 0x150f153a);
        c.round(knob, 15, WHITE);
        let sun = if day_over || t < 0.5 { ACCENT } else { MUTED };
        let moon = if night_over || t >= 0.5 {
            ACCENT
        } else {
            MUTED
        };
        let (cx, cy) = (x + 17, y + 16);
        c.arc(Box2(cx - 4, cy - 4, 8, 8), 0., 360., sun, 1.65);
        for i in 0..8 {
            let angle = (i as f32 + t) * std::f32::consts::FRAC_PI_4;
            let (sy, sx) = angle.sin_cos();
            let point = |r: f32| (cx + (r * sx).round() as i32, cy + (r * sy).round() as i32);
            let (a, b) = point(7.);
            let (d, e) = point(9.);
            c.line(a, b, d, e, sun, 1.6);
        }
        let cx = cx + 35;
        c.arc(Box2(cx - 8, cy - 8, 16, 16), 7., 256., moon, 1.7);
        c.curve(
            [
                cx - 1,
                cy - 8,
                cx - 4,
                cy - 2,
                cx + 3,
                cy + 4,
                cx + 8,
                cy + 1,
            ],
            moon,
            1.7,
        );
        c.line(cx + 5, cy - 8, cx + 5, cy - 4, moon, 1.35);
        c.line(cx + 3, cy - 6, cx + 7, cy - 6, moon, 1.35);
    }
    fn caption(&mut self) {
        let c = self.c;
        let v = self.v;
        let w = if v.first { FIRST_W } else { v.width };
        let y = if v.first { 11 } else { 15 };
        let close = Box2(w - 51, y, 36, 32);
        let min = close.offset(-41, 0);
        if self.hit(min, Tap::Min) {
            c.round(min, 8, SOFT);
        }
        if self.hit(close, Tap::Close) {
            c.round(close, 8, CORAL);
        }
        c.line(w - 79, y + 16, w - 69, y + 16, MUTED, 1.4);
        c.line(w - 38, y + 11, w - 28, y + 21, MUTED, 1.4);
        c.line(w - 28, y + 11, w - 38, y + 21, MUTED, 1.4);
        if v.first {
            logo(c, 25, 14, false);
            c.text(Box2(67, 10, 159, 34), "Connect", 19, true, INK);
            self.theme_buttons(163, 11);
        } else if v.page == Page::Settings {
            self.glyph(Box2(23, 13, 37, 37), Icon::Back, Tap::Go(Page::Home), INK);
            c.text(Box2(69, 11, 180, 40), "设置", 21, true, INK);
        } else {
            logo(c, L - 2, 17, false);
            c.text(Box2(L + 40, 10, 180, 42), "Connect", 22, true, INK);
            self.theme_buttons(L + 143, 15);
            let r = Box2(w - 200, 13, 84, 36);
            c.right(
                Box2(r.0 - 112, r.1, 100, r.3),
                concat!("v", env!("CARGO_PKG_VERSION")),
                13,
                false,
                FADE,
            );
            let over = self.hit(r, Tap::Go(Page::Settings));
            if over {
                c.round(r, 10, SOFT);
            }
            icon(
                c,
                Icon::Settings,
                r.0 + 11,
                r.1 + 7,
                if over { INK } else { MUTED },
            );
            c.text(Box2(r.0 + 40, r.1, 41, 36), "设置", 14, false, INK);
            c.rect(Box2(w - 106, 21, 1, 20), LINE);
        }
    }
    pub fn main(&mut self) {
        self.t.targets.clear();
        let c = self.c;
        let v = self.v;
        c.set_tone(v.theme.level);
        let (w, h) = if v.first {
            (FIRST_W, FIRST_H)
        } else {
            (v.width, v.height)
        };
        c.rect(Box2(0, 0, w, h), if v.first { WHITE } else { BG });
        let lift = if !v.dialog() {
            self.t
                .transitioning
                .map(|t| ((1. - smooth(t, 180)) * 8.).round() as i32)
                .unwrap_or_default()
        } else {
            0
        };
        if v.first {
            self.welcome();
        } else {
            if lift > 0 {
                c.translate(0, lift);
            }
            match v.page {
                Page::Home => {
                    if v.session.is_some() {
                        self.live()
                    } else {
                        self.home()
                    }
                }
                Page::Settings => self.settings(),
            }
            if lift > 0 {
                c.translate(0, -lift);
                for (r, _) in &mut self.t.targets {
                    r.1 += lift;
                }
            }
        }
        self.caption();
        if v.dialog() {
            c.rect(Box2(0, 0, w, h), 0x64151c36);
            self.t.targets.clear();
            let dx = (w - W) / 2;
            let dy = (h - H) / 2;
            c.translate(dx, dy);
            self.dialog();
            c.translate(-dx, -dy);
            for (r, _) in &mut self.t.targets {
                r.0 += dx;
                r.1 += dy;
            }
        }
        if let Some(key) = self.t.key {
            if let Some((r, _)) = self.t.targets.iter().find(|(_, t)| *t == key) {
                c.border(r.inset(-2), 10, ACCENT, 1.5);
            }
        }
        if !v.note.is_empty() {
            let width = (c.measure(&v.note, 13, w - 58).0 + 45).clamp(176, w - 30);
            let r = Box2(
                (w - width) / 2,
                if v.first { 57 } else { h - 58 },
                width,
                38,
            );
            c.round(r, 12, 0xf720263e);
            c.center(r.inset(4), &v.note, 13, false, WHITE);
        }
    }
    fn welcome(&mut self) {
        let c = self.c;
        let v = self.v;
        let w = FIRST_W;
        c.text(Box2(26, 76, w - 52, 30), "数据保存位置", 18, true, INK);
        let field = Box2(28, 118, w - 56, 46);
        let over = self.hit(field, Tap::Drive);
        c.round(field, 10, if over { TINT } else { BG });
        c.border(field, 10, if over { ACCENT } else { LINE }, 1.);
        icon(c, Icon::Folder, 41, 130, MUTED);
        let path = v
            .destination()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "选择本地文件夹".into());
        let shown = if c.measure(&path, 14, 1200).0 > w - 190 && path.chars().count() > 22 {
            let tail = path
                .chars()
                .skip(path.chars().count() - 14)
                .collect::<String>();
            format!("{}…{}", path.chars().take(7).collect::<String>(), tail)
        } else {
            path
        };
        c.text(Box2(72, 119, w - 182, 44), &shown, 14, false, INK);
        c.center(Box2(w - 100, 118, 64, 46), "更改", 13, true, ACCENT);
        if v.destination().is_none() {
            c.text(
                Box2(27, 196, w - 202, 38),
                "请选择一个可写的本地文件夹",
                13,
                false,
                MUTED,
            );
        }
        self.button(Box2(w - 148, 193, 120, 42), "进入", Tap::Done, Primary);
    }
    fn home(&mut self) {
        let c = self.c;
        let v = self.v;
        let (w, h) = (v.width, v.height);
        let right = w - L;
        let width = right - L;
        let peers = &v.roster.peers;
        let pending = &v.roster.pending;
        let total = peers.len() + pending.len();
        let cap = v.capacity();
        let begin = (v.page_no * cap).min(total.saturating_sub(1) / cap * cap);
        let end = (begin + cap).min(total);
        let count = end - begin + 1;
        let compact = h < 550;
        let node_top = if compact { 116 } else { 131 };
        let top = node_top + if compact { 55 } else { 65 };
        let row = ((h - top - 88) / count as i32).clamp(68, 93);
        let height = row * count as i32 + 44;
        let title = if compact { 66 } else { 79 };
        c.text(Box2(L - 2, title, 160, 40), "设备列表", 23, true, INK);
        let status = if let Some(t) = &v.tunnel {
            match t.stage {
                Stage::Await => "等待对方同意组网".into(),
                Stage::Adapter => "正在创建虚拟网卡".into(),
                Stage::Up(path, ms) => format!("已组网   ·   {}   ·   {ms} ms", path.label()),
            }
        } else {
            match v.status {
                Status::Online if !pending.is_empty() => {
                    format!("{} 台新设备请求加入", pending.len())
                }
                Status::Online if v.mesh.values().any(|s| matches!(s, Stage::Adapter)) => {
                    "正在创建虚拟网卡".into()
                }
                Status::Online if v.linked() => format!(
                    "{} 台在线  ·  {} 台已与本机组网",
                    peers.len() + 1,
                    v.mesh
                        .values()
                        .filter(|s| matches!(s, Stage::Up(..)))
                        .count()
                ),
                Status::Online => format!("{} 台电脑在线", peers.len() + 1),
                Status::Starting => "正在连接节点".into(),
                Status::Waiting => "等待设备确认".into(),
                Status::Offline => "正在重新连接".into(),
            }
        };
        let sw = c.measure(&status, 13, 271).0;
        let end_label = if v.tunnel.is_some() {
            right - 107
        } else {
            right
        };
        dot(
            c,
            end_label - sw - 12,
            title + 22,
            v.status == Status::Online && pending.is_empty(),
        );
        c.right(
            Box2(end_label - 279, title + 4, 279, 36),
            &status,
            13,
            false,
            if pending.is_empty() { MUTED } else { AMBER },
        );
        if v.tunnel.is_some() {
            self.button(
                Box2(right - 91, title + 4, 91, 32),
                "断开组网",
                Tap::DisconnectLan,
                Danger,
            );
        }
        let ip = w - 456;
        let state = w - 277;
        let cy = node_top + if compact { 20 } else { 24 };
        let online = matches!(v.status, Status::Online | Status::Waiting);
        let node_x = L + 9;
        for j in [-7, 3] {
            let y = cy + j - 2;
            c.border(Box2(node_x, y, 22, 8), 2, MUTED, 1.35);
            c.circle(node_x + 5, y + 4, 1, if online { ACCENT } else { FADE });
        }
        c.text(Box2(L + 43, cy - 16, 80, 32), "云服务器", 14, true, INK);
        c.text(
            Box2(L + 119, cy - 16, state - L - 220, 32),
            crate::net::profile().label.trim(),
            13,
            false,
            MUTED,
        );
        c.right(
            Box2(state - 104, cy - 16, 75, 32),
            crate::net::profile().region.trim(),
            13,
            false,
            MUTED,
        );
        dot(c, state + 6, cy, online);
        c.text(
            Box2(state + 20, cy - 16, 78, 32),
            if online {
                "在线"
            } else if v.status == Status::Starting {
                "连接中"
            } else {
                "离线"
            },
            13,
            false,
            INK,
        );
        if v.admin() {
            self.button(
                Box2(state + 58, cy - 16, 85, 32),
                if v.node_offer.is_some() { "节点更新" } else { "节点设置" },
                Tap::NodeSettings,
                if v.node_offer.is_some() { Primary } else { Quiet },
            );
        }
        if let Some(rtt) = v.ping.filter(|_| online) {
            let x = right - 90;
            for j in 0..4 {
                let n = 4 + 3 * j;
                let level = if rtt < 60 {
                    4
                } else if rtt < 120 {
                    3
                } else if rtt < 220 {
                    2
                } else {
                    1
                };
                c.round(
                    Box2(x + j * 4, cy + 6 - n, 3, n),
                    1,
                    if j < level { MUTED } else { LINE },
                );
            }
            c.right(
                Box2(right - 72, cy - 15, 66, 30),
                &format!("{rtt} ms"),
                14,
                false,
                MUTED,
            );
        } else if v.status == Status::Offline {
            self.button(
                Box2(right - 98, cy - 16, 92, 32),
                "重新连接",
                Tap::Refresh,
                Plain,
            );
        }
        self.card(Box2(L, top, width, height));
        for (x, t) in [(L + 24, "设备"), (ip, "虚拟 IP"), (state, "连接状态")] {
            c.text(Box2(x, top + 2, 144, 41), t, 12, false, FADE);
        }
        for i in 0..count {
            let y = top + 44 + i as i32 * row;
            let cy = y + row / 2;
            c.rect(Box2(L + 22, y, width - 44, 1), SOFT);
            let local = i == 0;
            let new = i > 0 && begin + i - 1 < pending.len();
            let d = if local {
                Some(&v.me)
            } else if new {
                pending.get(begin + i - 1)
            } else {
                peers.get(begin + i - 1 - pending.len())
            };
            let x = L + 24;
            let name_x = L + 91;
            let room = ip - name_x - 15;
            if let Some(d) = d {
                let r = Box2(L + 9, y + 3, width - 18, row - 6);
                let unavailable = v
                    .tunnel
                    .as_ref()
                    .is_some_and(|t| t.link.device.id != d.id || !matches!(t.stage, Stage::Up(..)));
                if !local && !unavailable {
                    let tap = if new {
                        Tap::Admit(d.id)
                    } else {
                        Tap::Connection(d.id)
                    };
                    if self.hit(r, tap) {
                        c.round(r, 10, 0xfff7f8ff);
                    }
                }
                machine(c, x - 2, cy - 24, local);
                let name = if local && d.name == d.computer {
                    "我的电脑"
                } else {
                    &d.name
                };
                let nw = if local { room - 53 } else { room };
                c.text(Box2(name_x, cy - 26, nw, 27), name, 16, true, INK);
                if local {
                    let x = name_x + (c.measure(name, 16, 600).0 + 8).min(nw + 3);
                    c.round(Box2(x, cy - 22, 41, 21), 6, TINT);
                    c.center(Box2(x, cy - 22, 41, 21), "本机", 11, true, ACCENT);
                }
                c.text(
                    Box2(name_x, cy + 4, room, 23),
                    &d.computer,
                    12,
                    false,
                    MUTED,
                );
                if let Some(address) = v.ip(d.id) {
                    let r = Box2(ip - 6, cy - 16, 163, 32);
                    let over = self.hit(r, Tap::Copy(d.id));
                    if over {
                        c.round(r, 8, TINT);
                    }
                    c.text(
                        Box2(ip, cy - 17, 133, 34),
                        &address.to_string(),
                        15,
                        false,
                        if over { ACCENT } else { INK },
                    );
                    let x = ip + c.measure(&address.to_string(), 15, 150).0 + 4;
                    c.border(
                        Box2(x + 4, cy - 3, 9, 11),
                        2,
                        if over { ACCENT } else { 0xffa5acbf },
                        1.3,
                    );
                    c.line(
                        x + 1,
                        cy + 4,
                        x + 1,
                        cy - 6,
                        if over { ACCENT } else { 0xffa5acbf },
                        1.3,
                    );
                    c.line(
                        x + 1,
                        cy - 6,
                        x + 8,
                        cy - 6,
                        if over { ACCENT } else { 0xffa5acbf },
                        1.3,
                    );
                } else {
                    c.text(
                        Box2(ip, cy - 15, 163, 30),
                        if new { "确认后分配" } else { "待分配" },
                        13,
                        false,
                        FADE,
                    );
                }
                let online = !new && v.status == Status::Online;
                let status = if new {
                    "待确认"
                } else if online {
                    "在线"
                } else if v.status == Status::Waiting {
                    "待确认"
                } else {
                    "未连接"
                };
                if local || new || !online {
                    dot(c, state + 6, cy, online);
                    c.text(
                        Box2(state + 20, cy - 17, 105, 34),
                        status,
                        13,
                        false,
                        if new { AMBER } else { INK },
                    );
                } else {
                    let stage = v.lan_stage(d.id);
                    let on_demand = !v.roster.wants(d.id) && !matches!(stage, Some(Stage::Up(..)));
                    let (text, tone) = match v.latency(d.id) {
                        _ if on_demand => ("按需连接".into(), MUTED),
                        Some((r, ms)) if r.direct() => (format!("直连  {} ms", ms.max(1)), INK),
                        Some((crate::net::Route::Relay, ms)) => {
                            (format!("中继  {} ms", ms.max(1)), AMBER)
                        }
                        _ if v.delays.get(&d.id) == Some(&None) => ("暂未测得".into(), MUTED),
                        _ => ("测量中…".into(), MUTED),
                    };
                    dot(c, state + 6, cy - 10, true);
                    c.text(Box2(state + 20, cy - 25, 118, 29), &text, 14, true, tone);
                    let label = match stage {
                        Some(Stage::Await) => "正在组网",
                        Some(Stage::Adapter) => "等待网卡授权",
                        Some(Stage::Up(..)) => "局域网已连通",
                        None if on_demand => "可直接串流",
                        None if !v.prefs.auto_lan => "未自动组网",
                        None => "局域网未连接",
                    };
                    c.text(Box2(state + 20, cy + 3, 119, 24), label, 12, false, MUTED);
                }
                if local {
                    c.right(
                        Box2(right - 136, cy - 16, 112, 32),
                        &d.badge(),
                        12,
                        false,
                        FADE,
                    );
                } else if new {
                    self.button(
                        Box2(right - 110, cy - 18, 86, 36),
                        "核对设备",
                        Tap::Admit(d.id),
                        Light,
                    );
                } else if !unavailable {
                    self.button(
                        Box2(right - 110, cy - 18, 86, 36),
                        "连接",
                        Tap::Connection(d.id),
                        Primary,
                    );
                }
            }
        }
        let after = top + height;
        if total != 0 || v.status != Status::Online {
            let line = match v.status {
                Status::Waiting => "请让网络创建者核对上方的本机编号，确认后即可连接。",
                Status::Offline => "暂时连不上云服务器，将自动重试。",
                Status::Starting => "正在获取在线设备…",
                _ if !pending.is_empty() => "新设备需要你确认。请先和朋友核对设备编号。",
                _ if v.roster.background.is_some() && v.prefs.auto_lan => {
                    "超过 6 台时保留已有连接。点「连接」即可按需组网或直接串流。"
                }
                _ if v.roster.background.is_some() => {
                    "自动组网已关闭。点「连接」可手动邀请组网或直接串流。"
                }
                _ if v.linked() => {
                    "点击虚拟 IP 即可复制。已组网的设备可互相 ping 或连接开放的服务。"
                }
                _ if v.prefs.auto_lan => {
                    "自动组网已开启。两端启用虚拟网卡后，就能使用虚拟 IP 连接。"
                }
                _ => "点击虚拟 IP 即可复制。自动组网已关闭，可在设置中开启。",
            };
            c.text(
                Box2(L + 1, after + 7, width - 120, 35),
                line,
                12,
                false,
                MUTED,
            );
            self.pager(total, cap, after + 10);
        }
    }
    fn pager(&mut self, n: usize, size: usize, y: i32) {
        if n <= size {
            return;
        }
        let c = self.c;
        let pages = n.div_ceil(size);
        let page = self.v.page_no.min(pages - 1);
        let end = if self.v.modal == Some(Modal::Members) {
            732
        } else if self.v.dialog() {
            639
        } else {
            self.v.width - L
        };
        if page > 0 {
            self.glyph(Box2(end - 120, y, 29, 29), Icon::Back, Tap::Previous, MUTED);
        }
        c.center(
            Box2(end - 88, y, 56, 29),
            &format!("{} / {}", page + 1, pages),
            13,
            true,
            MUTED,
        );
        if page + 1 < pages {
            self.glyph(Box2(end - 29, y, 29, 29), Icon::Next, Tap::Next, MUTED);
        }
    }
    fn option(&mut self, y: i32, label: &str, desc: &str, on: bool, tap: Tap) {
        let c = self.c;
        let right = self.v.width - L;
        c.text(
            Box2(L + 23, y + 8, right - L - 120, 26),
            label,
            14,
            true,
            INK,
        );
        c.text(
            Box2(L + 23, y + 35, right - L - 120, 22),
            desc,
            12,
            false,
            MUTED,
        );
        self.switch(right - 66, y + 21, on, tap);
    }
    fn settings(&mut self) {
        let c = self.c;
        let v = self.v;
        let width = v.width - L * 2;
        let right = v.width - L;
        let x = L + 23;
        let inner = width - 46;
        let y0 =
            START - v.offset + ((1. - self.t.step(Tap::Jump(v.section()))) * 9.).round() as i32;
        let s = v.prefs.settings;
        c.clip(Box2(0, START, v.width, v.height - START));
        let header = |i: usize| {
            if i != v.section() {
                return None;
            }
            let (h, label) = SECTIONS[i];
            let y = y0;
            if y + h + 58 < START || y > v.height {
                return None;
            }
            c.text(Box2(L - 1, y + 13, 197, 32), label, 17, true, INK);
            let b = Box2(L, y + 55, width, h);
            c.round(b, 14, WHITE);
            c.border(b, 14, LINE, 1.);
            Some(y + 55)
        };
        let line = |y| c.rect(Box2(x, y, inner, 1), SOFT);
        let pair = |y, label: &str, value: &str, reserved| {
            c.text(Box2(x, y + 8, 260, 26), label, 14, true, INK);
            c.text(Box2(x, y + 34, inner - reserved, 23), value, 13, false, MUTED);
        };
        if let Some(y) = header(0) {
            pair(y + 4, &v.me.name, &peer_line(&v.me), if v.admin() { 228 } else { 134 });
            self.button(
                Box2(right - 111, y + 18, 88, 35),
                "改昵称",
                Tap::Name,
                Plain,
            );
            line(y + 70);
            self.option(
                y + 72,
                "最小化到托盘",
                "开启后只在任务栏右侧保留图标。最小化时始终保持在线。",
                v.prefs.minimize_to_tray,
                Tap::MinimizeToTray,
            );
            line(y + 138);
            self.option(
                y + 140,
                "优先使用本机网络",
                "优先走有线或 Wi-Fi，减少全局 VPN 绕路。直连时对方可见真实出口 IP。",
                !v.prefs.system_network,
                Tap::Physical,
            );
            c.right(
                Box2(right - 337, y + 147, 233, 27),
                v.network,
                12,
                false,
                MUTED,
            );
            line(y + 206);
            self.option(
                y + 208,
                "自动组建虚拟局域网",
                "与已批准的在线设备互通。关闭后，已建立的自动组网会断开。",
                v.prefs.auto_lan,
                Tap::AutoLan,
            );
            line(y + 274);
            c.text(Box2(x, y + 282, 264, 28), "数据保存位置", 14, true, INK);
            let path = v
                .destination()
                .map(|s| s.display().to_string())
                .unwrap_or_else(|| "当前程序目录".into());
            c.text(Box2(x, y + 307, inner - 125, 28), &path, 13, false, MUTED);
            if !v.busy() {
                self.button(
                    Box2(right - 111, y + 291, 88, 35),
                    "更改",
                    Tap::Drive,
                    Plain,
                );
            }
            if v.admin() {
                self.button(
                    Box2(right - 102, y - 44, 102, 33),
                    "节点设置",
                    Tap::NodeSettings,
                    Plain,
                );
                self.button(
                    Box2(right - 228, y + 18, 103, 35),
                    "管理设备",
                    Tap::Members,
                    Plain,
                );
            }
        }
        if let Some(y) = header(1) {
            self.button(
                Box2(right - 102, y - 44, 102, 33),
                "恢复自动",
                Tap::Auto,
                Quiet,
            );
            let label = |n: u32| {
                if n == 0 {
                    "自动".to_string()
                } else {
                    n.to_string()
                }
            };
            for (j, (name, units)) in [("分辨率", ""), ("帧率", "FPS"), ("码率上限", "Mbps")]
                .into_iter()
                .enumerate()
            {
                let a = y + 13 + j as i32 * 57;
                c.text(Box2(x, a, 114, 39), name, 14, true, INK);
                c.right(Box2(right - 92, a, 68, 39), units, 12, false, MUTED);
                let r = Box2(x + 114, a, inner - 177, 39);
                match j {
                    0 => self.segment(
                        r,
                        quality::RESOLUTIONS.iter().map(|&n| {
                            (
                                match n {
                                    0 => "自动".into(),
                                    2160 => "4K".into(),
                                    _ => format!("{n}p"),
                                },
                                Tap::Res(n),
                                n == s.height,
                            )
                        }),
                    ),
                    1 => self.segment(
                        r,
                        quality::FPS
                            .iter()
                            .map(|&n| (label(n), Tap::Fps(n), n == s.fps)),
                    ),
                    _ => self.segment(
                        r,
                        quality::RATES
                            .iter()
                            .map(|&n| (label(n), Tap::Rate(n), n == s.mbps)),
                    ),
                }
            }
            line(y + 183);
            self.option(
                y + 186,
                "自动启用 HDR",
                "两端屏幕都已开启 HDR 且支持 10 位视频时生效。",
                !s.sdr_only && !s.h264_only,
                Tap::HDR,
            );
            line(y + 254);
            self.option(
                y + 256,
                "兼容模式",
                "使用 H.264 和标准色彩，适合较旧的显卡。",
                s.h264_only,
                Tap::Legacy,
            );
            c.round(Box2(x - 5, y + 327, inner + 10, 40), 9, BG);
            c.text(
                Box2(x + 7, y + 328, inner - 12, 38),
                if v.mode.is_empty() {
                    "自动模式会结合两端屏幕、可用带宽和丢包情况调节画质。"
                } else {
                    &v.mode
                },
                13,
                false,
                MUTED,
            );
        }
        if let Some(y) = header(2) {
            self.option(
                y + 3,
                "观看时交换左右声道",
                "只改变这台电脑播放的串流声音。",
                v.prefs.playback_swap,
                Tap::PlaySwap,
            );
            line(y + 69);
            self.option(
                y + 70,
                "共享时交换左右声道",
                "发送前校正方向，单独记住当前输出设备的设置。",
                v.flip,
                Tap::SendSwap,
            );
            line(y + 135);
            self.option(
                y + 136,
                "消息提示音",
                "发送消息和收到悬浮消息时，播放不同的提示音。",
                !v.prefs.quiet_chat,
                Tap::PopSound,
            );
            let y = y + 66;
            line(y + 135);
            c.text(
                Box2(x, y + 137, inner - 126, 43),
                if v.audio_testing {
                    "正在检测左右声道…"
                } else {
                    "48 kHz   ·   立体声   ·   自动码率"
                },
                13,
                false,
                MUTED,
            );
            if !v.busy() {
                self.button(
                    Box2(right - 122, y + 142, 99, 33),
                    "检测声道",
                    Tap::Tones,
                    Light,
                );
            }
        }
        if let Some(y) = header(3) {
            c.text(Box2(x, y + 9, 310, 26), "游戏鼠标灵敏度", 14, true, INK);
            c.right(
                Box2(right - 235, y + 9, 212, 26),
                "F8   切换鼠标模式",
                12,
                false,
                MUTED,
            );
            let sensitivity = v.prefs.sensitivity.unwrap_or(100);
            self.segment(
                Box2(x, y + 42, inner, 38),
                input::SENSITIVITIES
                    .iter()
                    .map(|&n| (format!("{n}%"), Tap::Scale(n), n == sensitivity)),
            );
            c.text(
                Box2(x, y + 82, inner, 23),
                "默认使用游戏鼠标，100% 为原始移动量。按 F8 切换到桌面对齐。",
                12,
                false,
                MUTED,
            );
            line(y + 110);
            let desc = if v.driver {
                "主机手柄驱动已就绪，每只客机手柄独立接入。"
            } else {
                "接收远程手柄需要 ViGEmBus，发送手柄无需此驱动。"
            };
            pair(y + 111, "手柄与震动", desc, 134);
            if !v.busy() {
                self.button(
                    Box2(right - 122, y + 129, 99, 35),
                    "检测手柄",
                    Tap::Gamepads,
                    Plain,
                );
            } else if let Some(s) = &v.session {
                c.right(
                    Box2(right - 164, y + 129, 141, 36),
                    &format!("已接入 {} 只", s.metrics.pads),
                    13,
                    true,
                    ACCENT,
                );
            }
            use crate::haptics::{Drive, Mode, Strength};
            line(y + 179);
            let feedback = v.prefs.feedback;
            c.text(Box2(x, y + 189, 127, 35), "观看时震动", 14, true, INK);
            self.segment(
                Box2(x + 130, y + 189, inner - 130, 35),
                [
                    ("关闭", Mode::Off),
                    ("仅游戏", Mode::Standard),
                    ("跟随主机增强", Mode::Auto),
                ]
                .map(|(name, m)| (name.into(), Tap::Feedback(m), feedback.mode == m)),
            );
            c.text(
                Box2(x, y + 230, inner, 20),
                match feedback.mode {
                    Mode::Off => "关闭这台电脑接收的所有串流震动。",
                    Mode::Standard => {
                        "只接收游戏分配给每只手柄的震动，适合本机已有震动增强的情况。"
                    }
                    Mode::Auto => {
                        "保留各自的游戏震动。多只手柄时，第一只实际操作的手柄接收额外震动。"
                    }
                },
                12,
                false,
                MUTED,
            );
            if feedback.mode == Mode::Auto {
                c.text(Box2(x, y + 257, 127, 35), "增强力度", 14, true, INK);
                self.segment(
                    Box2(x + 130, y + 257, inner - 130, 35),
                    [
                        ("轻柔", Strength::Soft),
                        ("标准", Strength::Normal),
                        ("强劲", Strength::Strong),
                    ]
                    .map(|(name, m)| (name.into(), Tap::Power(m), feedback.strength == m)),
                );
                c.text(Box2(x, y + 302, 127, 35), "马达类型", 14, true, INK);
                self.segment(
                    Box2(x + 130, y + 302, inner - 130, 35),
                    [
                        ("自动识别", Drive::Auto),
                        ("转子", Drive::Rotor),
                        ("线性 / 音圈", Drive::Linear),
                    ]
                    .map(|(name, m)| (name.into(), Tap::DriveKind(m), feedback.drive == m)),
                );
            } else {
                c.round(Box2(x, y + 269, inner, 70), 9, TINT);
                c.text(
                    Box2(x + 14, y + 276, inner - 28, 26),
                    "增强力度和马达类型",
                    14,
                    true,
                    ACCENT,
                );
                c.text(
                    Box2(x + 14, y + 303, inner - 28, 25),
                    "选择「跟随主机增强」即可调整，不影响原生游戏震动。",
                    13,
                    false,
                    MUTED,
                );
            }
            line(y + 348);
            self.option(
                y + 350,
                "共享本机增强震动",
                "需配置本机适配器并允许声音和手柄。普通手柄仅接收握把震动。",
                !feedback.no_share,
                Tap::ShareEffects,
            );
        }
        if let Some(y) = header(4) {
            for (j, (label, desc)) in [
                ("电脑声音", "共享系统播放的声音，不使用麦克风。"),
                ("键盘", "允许对方在桌面和游戏中使用键盘。"),
                ("鼠标", "允许对方移动、点击、滚动和控制游戏视角。"),
                ("手柄", "只占用空闲位置。支持从本机适配器共享增强震动。"),
            ]
            .into_iter()
            .enumerate()
            {
                let a = y + 4 + 64 * j as i32;
                if j > 0 {
                    line(a);
                }
                self.option(a, label, desc, v.prefs.access.list()[j], Tap::Access(j));
            }
            c.round(Box2(x - 5, y + 261, inner + 10, 38), 9, TINT);
            c.text(
                Box2(x + 7, y + 261, inner - 12, 38),
                "每次共享前可以单独确认权限。按 Ctrl + Alt + F12 紧急断开。",
                13,
                false,
                ACCENT,
            );
        }
        if let Some(y) = header(5) {
            let (label, detail) = if !crate::net::profile().reports {
                ("记录本地诊断", "仅保存在本机。此客户端未启用日志上传。")
            } else if !v.roster.accept_reports || v.status != Status::Online {
                ("记录诊断并自动上传", "当前仅保存在本机。节点允许接收后将自动上传连接诊断。")
            } else {
                ("记录诊断并自动上传", "连接结束后压缩发送到节点。不含画面、声音、聊天或 IP。")
            };
            self.option(
                y + 5,
                label,
                detail,
                !v.prefs.no_logs,
                Tap::Logging,
            );
            line(y + 75);
            c.text(Box2(x, y + 89, inner - 232, 42), "本机日志 · 7 天内，最多 2 MB", 14, true, INK);
            self.button(
                Box2(right - 229, y + 92, 88, 35),
                "清空",
                Tap::ClearLogs,
                Quiet,
            );
            self.button(
                Box2(right - 127, y + 92, 104, 35),
                "打开文件夹",
                Tap::OpenLogs,
                Plain,
            );
            line(y + 147);
            let (v6, udp, varies) = match v.connectivity {
                Some((v6, udp, varies)) => (
                    if v6 {
                        "有 IPv6 地址"
                    } else {
                        "未发现公网 IPv6"
                    },
                    if udp {
                        "UDP 已验证"
                    } else {
                        "UDP 尚未验证"
                    },
                    varies,
                ),
                None => ("等待网络检测", "", false),
            };
            c.text(Box2(x, y + 155, inner, 26), "直连条件", 14, true, INK);
            let detail = if udp.is_empty() {
                v6.to_owned()
            } else {
                format!(
                    "{v6}   ·   {udp}   ·   {}",
                    if varies {
                        "网络地址映射会变化"
                    } else {
                        "以设备列表的实际路径为准"
                    }
                )
            };
            c.text(Box2(x, y + 181, inner, 25), &detail, 13, false, MUTED);
            let y = y + 72;
            line(y + 147);
            c.text(
                Box2(x, y + 163, inner - 125, 39),
                if v.gpu.is_empty() {
                    "按需启用硬件加速"
                } else {
                    &v.gpu
                },
                13,
                false,
                MUTED,
            );
            self.button(
                Box2(right - 120, y + 165, 97, 35),
                "开源组件",
                Tap::Info,
                Quiet,
            );
        }
        c.reset();
        let (a, b) = scrollbar(v);
        if v.limit() > 0 {
            c.round(Box2(v.width - 13, a, 5, b), 3, 0xffb9c0d2);
        }
        c.rect(Box2(0, 0, v.width, START), BG);
        c.rect(Box2(L, START - 1, width, 1), LINE);
        let mut x = L - 11;
        for (j, (_, name)) in SECTIONS.into_iter().enumerate() {
            let selected = v.section() == j;
            let w = if v.width < 800 { 42 } else { 52 } + name.chars().count() as i32 * 14;
            let r = Box2(x, 68, w, 43);
            if self.hit(r, Tap::Jump(j)) {
                c.round(r, 10, 0xffebedf5);
            }
            c.center(r, name, 14, selected, if selected { ACCENT } else { MUTED });
            if selected {
                let old = match self.t.previous {
                    Some(Tap::Jump(k)) => k,
                    _ => j,
                };
                let mut center = L - 11;
                for (k, (_, label)) in SECTIONS.iter().enumerate() {
                    let width =
                        if v.width < 800 { 42 } else { 52 } + label.chars().count() as i32 * 14;
                    if k == old {
                        center += width / 2;
                        break;
                    }
                    center += width + 3;
                }
                let left = center
                    + ((x + w / 2 - center) as f32 * self.t.step(Tap::Jump(j))).round() as i32;
                c.round(Box2(left - 14, START - 3, 28, 3), 2, ACCENT);
            }
            x += w + 3;
        }
    }
    fn live(&mut self) {
        let c = self.c;
        let v = self.v;
        let Some(session) = v.session.as_ref() else {
            return;
        };
        let m = session.metrics;
        let host = session.link.hosting;
        let d = &session.link.peer;
        let title = match session.phase {
            Phase::Calling if v.finding.is_some() => "正在建立连接",
            Phase::Calling => "等待对方接受",
            Phase::Ringing => "新的串流请求",
            Phase::Ending => "正在断开",
            Phase::Running if host => "正在共享屏幕",
            Phase::Running => "正在观看",
        };
        let right = v.width - L;
        let w = right - L;
        let compact = v.height < 571;
        let top = if compact { 119 } else { 143 };
        c.text(Box2(L - 2, top - 60, w - 145, 42), title, 23, true, INK);
        self.button(
            Box2(right - 106, top - 58, 106, 37),
            if session.active() {
                "断开串流"
            } else {
                "取消请求"
            },
            if session.active() {
                Tap::AskEnd
            } else {
                Tap::End
            },
            Danger,
        );
        let h = if compact { 82 } else { 108 };
        self.card(Box2(L, top, w, h));
        let y = top + h / 2;
        machine(c, L + 20, y - 24, false);
        let pair = v.pair_choice(d.id);
        let show_ip = pair.is_some() && v.ip(d.id).is_some();
        c.text(
            Box2(L + 86, y - 28, w - if show_ip { 450 } else { 310 }, 30),
            &d.name,
            18,
            true,
            INK,
        );
        if show_ip {
            self.peer_ip(d, Box2(right - 350, y - 27, 150, 28));
        }
        let info = if let Some(f) = m.format {
            format!(
                "{} × {}     {} FPS     {}{}",
                f.width,
                f.height,
                f.fps,
                f.codec(),
                if m.hdr { " · HDR 显示" } else { "" }
            )
        } else {
            "正在协商画面与直连路径…".into()
        };
        c.text(Box2(L + 86, y + 5, w - 270, 25), &info, 13, false, MUTED);
        let live_for = session.since.elapsed().as_secs();
        c.right(
            Box2(right - 190, y - 26, 166, 27),
            m.route.label(),
            14,
            true,
            ACCENT,
        );
        c.right(
            Box2(right - 190, y + 4, 166, 25),
            &format!(
                "{:02}:{:02}:{:02}",
                live_for / 3600,
                live_for / 60 % 60,
                live_for % 60
            ),
            14,
            false,
            MUTED,
        );
        if !session.active() {
            c.center(
                Box2(L, top + h + 48, w, 40),
                v.finding.unwrap_or("对方同意后才会传送画面和声音。"),
                15,
                false,
                MUTED,
            );
            return;
        }
        let y = top + h + if compact { 10 } else { 15 };
        let block = if compact { 104 } else { 128 };
        self.card(Box2(L, y, w, block));
        for (j, (label, val)) in [
            ("网络往返", format!("{} ms", m.rtt)),
            ("实际视频", format!("{:.1} Mbps", m.kbps as f32 / 1000.)),
            if m.route.tcp_direct() {
                // QUIC loss on the idle control route says nothing about
                // the retransmissions on the separate TCP sockets.
                (
                    "目标码率",
                    m.format.map_or_else(
                        || "—".into(),
                        |f| format!("{:.1} Mbps", f.kbps as f32 / 1000.),
                    ),
                )
            } else {
                (
                    if host { "主机丢包" } else { "回传丢包" },
                    format!("{:.1}%", m.loss as f32 / 10.),
                )
            },
            ("显示帧率", format!("{} FPS", m.fps)),
        ]
        .into_iter()
        .enumerate()
        {
            self.stat(
                L + 23 + (w - 20) * j as i32 / 4,
                y + if compact { 8 } else { 16 },
                146,
                label,
                &val,
            );
        }
        c.rect(Box2(L + 22, y + block - 39, w - 44, 1), SOFT);
        let engines = if let Some(f) = m.format {
            format!(
                "{}   编码 {:.1} ms        {}   解码 {:.1} ms",
                f.encoder(),
                m.encode_us as f32 / 1000.,
                if m.hardware { "D3D11" } else { "软件" },
                m.decode_us as f32 / 1000.
            )
        } else {
            "正在准备视频…".into()
        };
        c.text(
            Box2(L + 22, y + block - 36, w - 205, 30),
            &engines,
            12,
            false,
            MUTED,
        );
        c.right(
            Box2(right - 184, y + block - 36, 162, 30),
            &if let Some(status) = crate::pads::health::label(m.pad_status) {
                format!("{} 只 · {status}", m.pads)
            } else if m.effect {
                format!("{} 只手柄 · 增强震动", m.pads)
            } else {
                format!("{} 只客机手柄", m.pads)
            },
            12,
            false,
            if m.effect { ACCENT } else { MUTED },
        );
        let y = y + block + if compact { 10 } else { 15 };
        self.card(Box2(L, y, w, 75));
        c.text(
            Box2(L + 20, y + 9, 340, 22),
            if host {
                "本次授权 · 点击可随时更改"
            } else {
                "主机本次允许的操作"
            },
            12,
            false,
            MUTED,
        );
        c.right(
            Box2(right - 245, y + 9, 222, 22),
            m.audio.label(),
            12,
            false,
            MUTED,
        );
        self.grants(L + 21, y + 37, w - 42, session.access, host);
        let y = y + if compact { 86 } else { 95 };
        self.button(
            Box2(L, y, 152, 41),
            "聊天   Ctrl + Enter",
            Tap::Chat,
            Primary,
        );
        self.button(Box2(L + 164, y, 112, 41), "切换角色", Tap::Swap, Plain);
        if v.tunnel.is_some() {
            self.button(
                Box2(L + 288, y, 108, 41),
                "断开组网",
                Tap::DisconnectLan,
                Danger,
            );
        } else if let Some(on) = pair {
            self.button(
                Box2(L + 288, y, 108, 41),
                if on { "同时组网" } else { "断开组网" },
                Tap::Pair(d.id, on),
                if on { Plain } else { Danger },
            );
        } else if matches!(v.lan_stage(d.id), Some(Stage::Up(..))) {
            self.button(
                Box2(L + 288, y, 108, 41),
                "复制虚拟 IP",
                Tap::Copy(d.id),
                Plain,
            );
        } else if v.prefs.auto_lan && (v.linked() || v.lan_stage(d.id).is_some()) {
            c.center(Box2(L + 288, y, 108, 41), "正在组网", 13, false, MUTED);
        } else {
            self.button(Box2(L + 288, y, 108, 41), "同时组网", Tap::Lan(d.id), Plain);
        }
        self.button(Box2(L + 407, y, 111, 41), "快捷菜单", Tap::Quick, Plain);
        if !host {
            self.button(Box2(right - 126, y, 126, 41), "回到画面", Tap::Return, Dark);
        }
        if y + 78 <= v.height {
            c.text(
                Box2(L, y + 48, w, 26),
                "Ctrl + Tab   快捷菜单      Ctrl + Esc   断开串流      Ctrl + Alt + F12   紧急断开",
                12,
                false,
                MUTED,
            );
        }
    }
    fn grants(&mut self, x: i32, y: i32, w: i32, a: Access, can_edit: bool) {
        let c = self.c;
        for (i, name) in ["声音", "键盘", "鼠标", "手柄"].into_iter().enumerate() {
            let enabled = a.list()[i];
            let xx = x + w * i as i32 / 4;
            if can_edit {
                self.switch(xx, y, enabled, Tap::LiveAccess(i));
            } else {
                c.circle(xx + 11, y + 12, 10, if enabled { TINT } else { SOFT });
                icon(
                    c,
                    if enabled { Icon::Check } else { Icon::Close },
                    xx,
                    y + 1,
                    if enabled { ACCENT } else { FADE },
                );
            }
            c.text(
                Box2(xx + if can_edit { 48 } else { 29 }, y - 2, 62, 27),
                name,
                13,
                true,
                if enabled { INK } else { FADE },
            );
        }
    }
    fn modal_header(&mut self, box2: Box2, title: &str) {
        let c = self.c;
        let Box2(x, y, w, _) = box2;
        c.round(box2.offset(0, 8).inset(-3), 19, 0x17052529);
        c.round(box2, 18, WHITE);
        c.text(Box2(x + 26, y + 20, w - 85, 35), title, 19, true, INK);
        self.glyph(
            Box2(x + w - 55, y + 20, 32, 32),
            Icon::Close,
            Tap::Cancel,
            MUTED,
        );
    }
    fn actions(&mut self, box2: Box2, ok: &str, tap: Tap, danger: bool) {
        let Box2(x, y, w, h) = box2;
        self.button(
            Box2(x + w - 235, y + h - 64, 84, 38),
            "取消",
            Tap::Cancel,
            Quiet,
        );
        self.button(
            Box2(x + w - 141, y + h - 64, 114, 38),
            ok,
            tap,
            if danger { Danger } else { Primary },
        );
    }
    fn serve_dialog(&mut self, device: &Device, host: bool, incoming: bool) {
        let c = self.c;
        let nearby = if incoming {
            self.v.session.as_ref().is_some_and(|s| s.link.guard.nearby_requested.load(std::sync::atomic::Ordering::Acquire))
        } else {
            matches!(self.v.modal, Some(Modal::Share(_)))
        };
        let r = Box2(202, 113, 496, if nearby { 424 } else { 384 });
        let (title, desc, ok) = match (incoming, host) {
            (true, true) => (
                "请求观看你的屏幕",
                "同意后，对方可以看到你的主屏幕。",
                "同意共享",
            ),
            (true, false) => (
                "邀请你一起观看",
                "对方将向你共享屏幕，可以随时退出。",
                "接受邀请",
            ),
            (false, true) => (
                "共享你的屏幕",
                "对方接受后即可看见你的整个主屏幕。",
                "发起共享",
            ),
            (false, false) => (
                "切换为观看方",
                "结束当前串流后，请对方重新确认。",
                "请求观看",
            ),
        };
        self.modal_header(r, title);
        c.round(Box2(228, 182, 444, 79), 12, BG);
        avatar(c, 242, 198, 45, &device.name, TINT);
        c.text(Box2(303, 193, 352, 27), &device.name, 16, true, INK);
        c.text(
            Box2(303, 221, 344, 24),
            &peer_line(device),
            13,
            false,
            MUTED,
        );
        c.text(Box2(229, 271, 441, 29), desc, 14, false, MUTED);
        if host {
            c.text(Box2(229, 312, 445, 24), "允许对方使用", 13, true, INK);
            self.grants(230, 352, 441, self.v.local_access, true);
        } else {
            c.wrapped(
                Box2(229, 300, 440, 85),
                "只会接收对方的画面和已授权的声音。你的屏幕不会被共享。",
                13,
                MUTED,
            );
        }
        if nearby {
            c.text(Box2(229,396,375,26), if incoming {"同意尝试 Wi-Fi Direct · 仅本次"} else {"附近 Wi-Fi Direct · 仅本次"},14,true,INK);
            c.text(Box2(229,421,425,23), "只与身边的朋友配对。未开启或不可用时自动选路。",12,false,MUTED);
            self.switch(626,405,self.v.nearby,Tap::Nearby);
        }
        self.actions(
            r,
            ok,
            if incoming { Tap::Accept } else { Tap::Confirm },
            false,
        );
    }
    fn node_settings(&mut self) {
        use super::policy::{Feedback, Setting};
        let c = self.c;
        let editor = &self.v.policy;
        let r = Box2(174, 83, 552, 444);
        self.modal_header(r, "节点设置");
        if let Some(pkg) = &self.v.node_offer {
            c.text(Box2(305, 105, 207, 32), &format!("新版 v{} 已就绪",pkg.update.version), 13, false, ACCENT);
            if editor.pending.is_none() && !editor.dirty() {
                self.button(Box2(517, 104, 129, 33), "查看更新", Tap::ReviewNodeUpgrade, Primary);
            }
        } else {
            c.text(Box2(305, 105, 335, 32), crate::net::profile().label.trim(), 13, false, MUTED);
        }
        let fields = [
            (Setting::Join, Icon::Shield, "允许新设备申请", "每台新设备仍需你批准。关闭不影响已批准的设备。"),
            (Setting::Relay, Icon::Network, "允许中继", "直连失败时可借用节点传输。关闭只限制新中继连接。"),
            (Setting::Rendezvous, Icon::Link, "协助 TCP 直连", "节点为双方交换连接信息，画面和声音由设备直接传输。"),
            (Setting::Reports, Icon::Folder, "接收连接诊断", "仅接收客户端主动开启的诊断，不会替用户开启上传。"),
        ];
        for (i, (key, glyph, title, description)) in fields.into_iter().enumerate() {
            let y = 155 + i as i32 * 72;
            c.rect(Box2(200, y, 500, 1), SOFT);
            c.round(Box2(201, y + 17, 38, 38), 11, TINT);
            icon(c, glyph, 209, y + 25, ACCENT);
            c.text(Box2(254, y + 10, 388, 27), title, 14, true, INK);
            c.text(Box2(254, y + 37, 388, 23), description, 12, false, MUTED);
            match editor.draft {
                Some(draft) if editor.pending.is_none() => {
                    self.switch(655, y + 24, key.value(draft), Tap::PolicyToggle(key));
                }
                Some(draft) => {
                    c.right(Box2(632, y + 19, 65, 33), if key.value(draft) { "开启" } else { "关闭" }, 13, false, MUTED);
                }
                None => c.round(Box2(655, y + 29, 40, 14), 7, SOFT),
            }
        }
        c.rect(Box2(200, 443, 500, 1), LINE);
        let (message, color) = if let Some(request) = editor.pending {
            if request.change.is_some() {
                ("等待节点确认…", ACCENT)
            } else {
                ("正在读取节点设置…", MUTED)
            }
        } else if editor.dirty() {
            ("有未保存的更改", ACCENT)
        } else {
            match editor.feedback {
                Feedback::Ready => ("这些设置对整个节点生效", MUTED),
                Feedback::Saved => ("节点已确认并保存", SUCCESS),
                Feedback::Conflict => ("设置已被修改，已载入最新值，请重新选择", AMBER),
                Feedback::Unavailable => ("写入失败，当前显示节点原有设置", RED),
                Feedback::Unconfirmed => ("未收到节点确认，请重新读取设置", AMBER),
            }
        };
        c.text(Box2(201, 466, 279, 38), message, 13, false, color);
        let save = Box2(590, 466, 109, 38);
        if editor.pending.is_none() {
            if editor.draft.is_none() {
                self.button(save, "重新读取", Tap::PolicyRead, Primary);
                return;
            }
            self.button(
                Box2(494, 466, 86, 38),
                if editor.dirty() { "撤销更改" } else { "刷新" },
                Tap::PolicyRead,
                Quiet,
            );
            if editor.dirty() {
                self.button(save, "保存更改", Tap::PolicySave, Primary);
                return;
            }
        }
        c.round(save, 9, SOFT);
        c.center(save, "保存更改", 13, true, FADE);
    }
    fn dialog(&mut self) {
        let c = self.c;
        let v = self.v;
        if let Some(s) = &v.session {
            if s.phase == Phase::Ringing {
                return self.serve_dialog(&s.link.peer, s.link.hosting, true);
            }
        }
        let Some(m) = v.modal.as_ref() else { return };
        let r = Box2(250, 175, 400, 260);
        match m {
            Modal::ConfirmNodeUpgrade(pkg) => {
                let r = Box2(219, 182, 462, 246);
                self.modal_header(r, "更新并重启节点？");
                c.text(Box2(246, 244, 398, 29), &format!("Connect 节点  v{}",pkg.update.version), 15, true, INK);
                c.wrapped(Box2(246, 280, 400, 67),
                    "节点服务会短暂离线，其他设备的中继串流可能中断。保留配置和设备记录，云服务器本身不会重启。",
                    14, MUTED);
                self.button(Box2(402, 358, 93, 40), "稍后", Tap::Cancel, Quiet);
                self.button(Box2(506, 358, 147, 40), "确认更新并重启", Tap::Confirm, Primary);
            }
            Modal::Upgrade => {
                let r = Box2(250, 193, 400, 224);
                let failure = v.update.failure.map(|f| f.message());
                self.modal_header(
                    r,
                    if failure.is_some() {
                        "更新未完成"
                    } else {
                        "有可用更新"
                    },
                );
                c.wrapped(
                    Box2(276, 262, 346, 58),
                    if let Some(message) = failure.as_deref() {
                        message
                    } else if v.linked() {
                        "更新会短暂断开组网，重新打开后自动恢复。设备和设置将保留。"
                    } else {
                        "更新完成后将自动重新打开 Connect，保留你的设备和设置。"
                    },
                    14,
                    MUTED,
                );
                self.button(Box2(407, 349, 82, 40), "稍后", Tap::Cancel, Quiet);
                self.button(
                    Box2(499, 349, 124, 40),
                    if failure.is_some() {
                        "重试更新"
                    } else {
                        "立即更新"
                    },
                    Tap::Confirm,
                    Primary,
                );
            }
            Modal::Downloading => {
                let p = v.update.progress.unwrap_or(0).min(100);
                c.round(Box2(250, 225, 400, 160), 18, WHITE);
                c.text(
                    Box2(277, 250, 336, 32),
                    if p < 100 {
                        "正在更新"
                    } else {
                        "正在验证更新"
                    },
                    18,
                    true,
                    INK,
                );
                c.right(Box2(477, 250, 145, 32), &format!("{p}%"), 16, true, ACCENT);
                c.round(Box2(278, 310, 344, 8), 4, SOFT);
                if p > 0 {
                    c.round(
                        Box2(278, 310, (344 * i32::from(p) / 100).max(6), 8),
                        4,
                        ACCENT,
                    );
                }
            }
            Modal::Connect(peer) => {
                let b = Box2(228, 84, 444, 454);
                self.modal_header(b, &format!("连接到 {}", peer.name));
                c.text(Box2(254, 138, 385, 26), &peer_line(peer), 13, false, MUTED);
                let connected = v.tunnel.is_some();
                let pair = v.pair_choice(peer.id);
                for (j, (glyph, label, desc, tap)) in [
                    (
                        Icon::Monitor,
                        "观看对方屏幕",
                        "向朋友发送观看请求",
                        Tap::View(peer.id),
                    ),
                    (
                        Icon::ScreenShare,
                        "共享我的屏幕",
                        "选择要开放的声音和操作权限",
                        Tap::Share(peer.id),
                    ),
                    if connected {
                        (
                            Icon::Network,
                            "断开虚拟局域网",
                            "停止当前设备间的 IP 连接",
                            Tap::DisconnectLan,
                        )
                    } else if let Some(on) = pair {
                        (
                            Icon::Network,
                            if on {
                                "连接虚拟局域网"
                            } else {
                                "断开组网"
                            },
                            if on {
                                "仅与这台设备组网，串流可单独发起"
                            } else {
                                "仅断开这台设备的组网，不影响串流"
                            },
                            Tap::Pair(peer.id, on),
                        )
                    } else if matches!(v.lan_stage(peer.id), Some(Stage::Up(..))) {
                        (
                            Icon::Network,
                            "复制虚拟 IP",
                            "局域网已连通，可用虚拟 IP 连接应用",
                            Tap::Copy(peer.id),
                        )
                    } else if v.prefs.auto_lan && (v.linked() || v.lan_stage(peer.id).is_some()) {
                        (
                            Icon::Network,
                            "虚拟局域网",
                            "等待对方就绪 · 打开组网设置",
                            Tap::Go(Page::Settings),
                        )
                    } else {
                        (
                            Icon::Network,
                            "连接虚拟局域网",
                            "用虚拟 IP 连接应用，无需共享屏幕",
                            Tap::Lan(peer.id),
                        )
                    },
                ]
                .into_iter()
                .enumerate()
                {
                    let y = 180 + j as i32 * 92;
                    let r = Box2(249, y, 402, 82);
                    let over = self.hit(r, tap);
                    c.round(r, 12, if over { TINT } else { BG });
                    c.round(Box2(265, y + 19, 44, 44), 11, WHITE);
                    icon(c, glyph, 276, y + 30, ACCENT);
                    c.text(Box2(324, y + 13, 268, 27), label, 15, true, INK);
                    c.text(Box2(324, y + 43, 275, 23), desc, 12, false, MUTED);
                    icon(c, Icon::Next, 610, y + 30, if over { ACCENT } else { FADE });
                    if j == 2 && pair.is_some() {
                        self.peer_ip(peer, Box2(451, y + 12, 150, 28));
                    }
                }
                c.text(Box2(257,465,309,25),"附近 Wi-Fi Direct",14,true,INK);
                c.text(Box2(257,490,332,23),"仅本次串流 · 双方开启后尝试无线配对",12,false,MUTED);
                self.switch(603,477,v.nearby,Tap::Nearby);
            }
            Modal::LanIncoming => {
                if let Some(t) = &v.tunnel {
                    self.modal_header(r, "虚拟局域网邀请");
                    c.text(Box2(276, 234, 344, 26), &t.link.device.name, 16, true, INK);
                    c.text(
                        Box2(276, 260, 344, 24),
                        &peer_line(&t.link.device),
                        13,
                        false,
                        ACCENT,
                    );
                    c.wrapped(Box2(276,287,348,76),"允许对方通过虚拟 IP 访问你开放的网络服务。Windows 会请求授权创建虚拟网卡。此次不会共享屏幕或操作权限。",13,MUTED);
                    self.actions(r, "同意组网", Tap::Confirm, false);
                }
            }
            Modal::Network(peer) => {
                self.modal_header(r, "连接虚拟局域网");
                c.text(Box2(276, 236, 348, 26), &peer_line(peer), 13, true, INK);
                c.wrapped(Box2(276,268,349,89),"双方确认后，允许这台设备通过虚拟 IP 访问你开放的网络服务。Windows 会请求授权启用虚拟网卡。不会共享屏幕、声音或键鼠。",13,MUTED);
                self.actions(r, "发起组网", Tap::Confirm, false);
            }
            Modal::Rename => {
                self.modal_header(r, "修改昵称");
                c.text(
                    Box2(277, 237, 345, 23),
                    "电脑名称和设备编号将保持不变。",
                    13,
                    false,
                    MUTED,
                );
                c.round(EDIT_FIELD, 10, WHITE);
                c.border(EDIT_FIELD, 10, ACCENT, 1.5);
                c.text(Box2(277, 331, 344, 21), &peer_line(&v.me), 12, false, MUTED);
                self.actions(r, "保存", Tap::Done, false);
            }
            Modal::Share(d) => self.serve_dialog(d, true, false),
            Modal::Switch(d, host) => self.serve_dialog(d, *host, false),
            Modal::ConfirmTrust(peer) => {
                self.modal_header(r, "允许设备加入");
                c.text(Box2(276, 240, 343, 25), &peer.name, 16, true, INK);
                c.text(Box2(276, 268, 343, 22), &peer_line(peer), 13, true, ACCENT);
                c.wrapped(
                    Box2(276, 297, 343, 56),
                    "请和朋友核对编号。加入后可自动组网，访问彼此开放的网络服务。串流仍需双方同意。",
                    13,
                    MUTED,
                );
                self.actions(r, "允许加入", Tap::Confirm, false);
                self.button(Box2(275, 371, 70, 38), "忽略", Tap::Ignore(peer.id), Quiet);
            }
            Modal::ConfirmForget(member) => {
                let r = Box2(215, 146, 470, 317);
                self.modal_header(r, "移除这台设备");
                let known = member.device.as_ref();
                c.round(Box2(239, 213, 422, 91), 12, BG);
                c.text(
                    Box2(255, 221, 386, 25),
                    known.map_or("待识别设备", |d| d.name.as_str()),
                    16,
                    true,
                    INK,
                );
                c.text(
                    Box2(255, 247, 386, 20),
                    known.map_or("尚未获取电脑名称", |d| d.computer.as_str()),
                    13,
                    false,
                    MUTED,
                );
                c.text(
                    Box2(255, 270, 390, 23),
                    &format!("{}     ·     {}", member_ip(member), badge(member.id)),
                    13,
                    true,
                    ACCENT,
                );
                c.wrapped(
                    Box2(241, 321, 421, 64),
                    "移除后，这台设备将无法继续连接或查看在线列表。再次加入需要你重新批准。",
                    14,
                    MUTED,
                );
                self.actions(r, "移除设备", Tap::Confirm, true);
            }
            Modal::NodeSettings => self.node_settings(),
            Modal::Members => {
                let r = Box2(139, 72, 622, 465);
                self.modal_header(r, "管理设备");
                let peers = &v.roster.peers;
                let n = peers.len() + v.roster.offline.len();
                c.text(
                    Box2(283, 93, 320, 33),
                    &format!("已批准 {n} 台   ·   在线 {} 台", peers.len()),
                    13,
                    false,
                    MUTED,
                );
                if n == 0 {
                    c.center(
                        Box2(220, 243, 460, 68),
                        "仅有这台电脑，等待朋友首次加入。",
                        14,
                        false,
                        MUTED,
                    );
                }
                let from = (v.page_no * 5).min(n.saturating_sub(1) / 5 * 5);
                for i in from..(from + 5).min(n) {
                    let y = 143 + (i - from) as i32 * 67;
                    let online = i < peers.len();
                    let id = if online {
                        peers[i].id
                    } else {
                        v.roster.offline[i - peers.len()]
                    };
                    let Some(member) = v.roster.member(id) else {
                        continue;
                    };
                    let known = member.device.as_ref();
                    dot(c, 169, y + 28, online);
                    c.text(
                        Box2(185, y + 4, 250, 24),
                        known.map_or("待识别设备", |d| d.name.as_str()),
                        15,
                        true,
                        INK,
                    );
                    c.text(
                        Box2(185, y + 29, 250, 22),
                        known.map_or("下次上线后将显示名称", |d| d.computer.as_str()),
                        13,
                        false,
                        MUTED,
                    );
                    c.text(
                        Box2(448, y + 5, 154, 22),
                        &member_ip(&member),
                        14,
                        false,
                        INK,
                    );
                    c.text(Box2(448, y + 30, 154, 20), &badge(id), 13, false, MUTED);
                    c.text(
                        Box2(604, y + 15, 52, 26),
                        if online { "在线" } else { "离线" },
                        13,
                        online,
                        if online { SUCCESS } else { MUTED },
                    );
                    self.button(Box2(669, y + 10, 65, 35), "移除", Tap::Remove(id), Danger);
                    c.rect(Box2(165, y + 60, 570, 1), SOFT);
                }
                if n > 0 {
                    c.text(
                        Box2(166, 487, 416, 26),
                        "离线时显示上次的昵称与电脑名。移除前请核对设备编号。",
                        12,
                        false,
                        MUTED,
                    );
                }
                self.pager(n, 5, 486);
            }
            Modal::TestAudio => {
                self.modal_header(r, "检测声道方向");
                c.wrapped(Box2(276,235,348,110),"将依次播放左、右两段轻声测试音，检查共享系统声音时是否需要反转。请先暂停其他播放。不会打开麦克风或保存音频。",14,MUTED);
                self.actions(r, "开始检测", Tap::Confirm, false);
            }
            Modal::Pads => self.pad_dialog(),
            Modal::Credits => {
                let b = Box2(217, 102, 466, 404);
                self.modal_header(b, "开源组件");
                for (j, (label, val)) in [
                    ("设备直连", "iroh   ·   QUIC   ·   rustls   ·   Wintun"),
                    ("画面", "FFmpeg   ·   oneVPL   ·   OpenH264"),
                    ("丢包恢复", "reed-solomon-simd"),
                    ("声音", "CPAL   ·   Opus   ·   SpeexDSP"),
                    ("控制器", "SDL 3   ·   ViGEm Client"),
                    ("界面", "Rust   ·   windows-sys   ·   GDI+"),
                ]
                .into_iter()
                .enumerate()
                {
                    let y = 166 + j as i32 * 39;
                    c.text(Box2(245, y, 98, 35), label, 13, true, INK);
                    c.text(Box2(342, y, 329, 35), val, 13, false, MUTED);
                }
                c.wrapped(
                    Box2(245, 407, 411, 70),
                    "硬件加速依赖显卡驱动。FFmpeg 使用 LGPL 配置。各开源组件的版权归原作者所有。",
                    13,
                    MUTED,
                );
            }
            Modal::Exit => {
                self.modal_header(r, "断开连接并退出");
                c.wrapped(
                    Box2(276, 232, 343, 105),
                    "退出后将结束当前串流和虚拟局域网连接，并清除本次聊天记录。",
                    14,
                    MUTED,
                );
                self.actions(r, "断开并退出", Tap::Confirm, true);
            }
        }
    }
    fn pad_dialog(&mut self) {
        let c = self.c;
        let r = Box2(180, 68, 540, 474);
        self.modal_header(r, "手柄检测");
        c.text(
            Box2(206, 129, 480, 25),
            "逐只转动摇杆或按键，确认指示点只在对应手柄上变化。",
            13,
            false,
            MUTED,
        );
        if self.v.pads.iter().all(Option::is_none) {
            c.center(
                Box2(203, 265, 491, 52),
                "正在等待已连接的手柄…",
                15,
                false,
                MUTED,
            );
        }
        for (i, entry) in self.v.pads.iter().enumerate() {
            let Some(p) = entry else { continue };
            let y = 171 + 82 * i as i32;
            c.round(Box2(206, y, 488, 74), 12, BG);
            c.text(
                Box2(221, y + 9, 226, 25),
                &format!("{}   {}", i + 1, p.name),
                13,
                true,
                INK,
            );
            c.text(
                Box2(221, y + 37, 216, 24),
                if p.down != 0 {
                    "检测到按键"
                } else {
                    "左摇杆    /    右摇杆"
                },
                12,
                false,
                if p.down != 0 { ACCENT } else { FADE },
            );
            for j in 0..2 {
                let x = 465 + j as i32 * 54;
                c.circle(x, y + 37, 21, 0xffe2e7f4);
                c.circle(x, y + 37, 19, WHITE);
                let dx = p.axes[j * 2] as i32 * 14 / 32768;
                let dy = -(p.axes[j * 2 + 1] as i32) * 14 / 32768;
                c.circle(
                    x + dx,
                    y + 37 + dy,
                    5,
                    if j == 0 { ACCENT } else { 0xff5279cc },
                );
            }
            if p.rumble {
                self.button(
                    Box2(581, y + 18, 98, 36),
                    "测试震动",
                    Tap::Vibrate(i),
                    Light,
                );
            }
        }
        c.text(
            Box2(207, 500, 490, 23),
            "震动测试只会发送给点击的这一只手柄。",
            12,
            false,
            MUTED,
        );
    }
}

#[cfg(test)]
mod pair_tests {
    use super::*;
    use crate::net::Route;
    use anyhow::{Context, Result, ensure};
    use connect_link::{Id, Roster};
    use std::{ptr::null_mut, time::Instant};

    fn id(n: u8) -> Id {
        iroh::SecretKey::from_bytes(&[n; 32]).public()
    }
    fn device(n: u8) -> Device {
        Device {
            id: id(n),
            name: format!("测试设备{n}"),
            computer: format!("QA-{n}"),
        }
    }
    fn roster(n: u8, selected: Option<&[u8]>) -> Roster {
        Roster {
            allowed: true,
            peers: (2..=n).map(device).collect(),
            leases: (1..=n).map(|i| (id(i), i + 1)).collect(),
            background: selected.map(|s| s.iter().copied().map(id).collect()),
            ..Default::default()
        }
    }
    fn view() -> View {
        let mut v = View::new(Prefs::default(), id(1));
        v.me = device(1);
        v.first = false;
        v.path = None;
        v
    }
    #[test]
    fn selected_peers_keep_rtt_and_late_reports_cannot_revive_removed_peers() {
        let mut v = view();
        v.apply_roster(roster(6, None));
        let report = |v: &mut View, p: Id| {
            v.peer_rtt(p, Some((Route::V4, 21)));
            v.mesh_stage(p, Some(Stage::Up(Route::V4, 20)));
        };
        for p in [id(2), id(3)] {
            assert_eq!(v.pair_choice(p), None);
            report(&mut v, p);
            assert_eq!(v.latency(p), Some((Route::V4, 20)));
        }
        v.apply_roster(roster(7, Some(&[2])));
        assert_eq!(v.pair_choice(id(2)), Some(false));
        assert_eq!(v.latency(id(2)), Some((Route::V4, 20)));
        assert_eq!(v.pair_choice(id(3)), Some(true));
        assert_eq!(v.latency(id(3)), None);
        report(&mut v, id(3));
        assert_eq!(v.latency(id(3)), None);
        assert!(!v.delays.contains_key(&id(3)));
        v.apply_roster(roster(7, Some(&[])));
        report(&mut v, id(2));
        assert!(v.delays.is_empty() && v.mesh.is_empty());
        v.apply_roster(roster(6, None));
        report(&mut v, id(2));
        report(&mut v, id(6));
        let mut changed = roster(5, None);
        changed.leases.insert(id(2), 99);
        v.apply_roster(changed);
        report(&mut v, id(6));
        assert!(v.delays.is_empty() && v.mesh.is_empty());
        report(&mut v, id(2));
        v.apply_roster(Roster::default());
        report(&mut v, id(2));
        assert!(v.delays.is_empty() && v.mesh.is_empty());
    }
    fn controls(v: &View, expected: &[Tap]) -> Result<()> {
        for scale in [1., 1.25, 2.] {
            let px = |n| crate::ui::platform::px(n, scale);
            let frame =
                Buffer::new(null_mut(), px(v.width), px(v.height), scale).context("memory DIB")?;
            let mut touch = Touch::default();
            Paint {
                c: frame.canvas(),
                t: &mut touch,
                v,
            }
            .main();
            for tap in expected {
                let (r, _) = touch
                    .targets
                    .iter()
                    .rev()
                    .find(|(_, t)| t == tap)
                    .with_context(|| format!("missing {tap:?}"))?;
                ensure!(
                    r.0 >= 0 && r.1 >= 0 && r.0 + r.2 <= v.width && r.1 + r.3 <= v.height,
                    "out of bounds {tap:?} {r:?}"
                );
                ensure!(
                    touch.find(r.0 + r.2 / 2, r.1 + r.3 / 2) == Some(*tap),
                    "wrong click target {tap:?} {r:?}"
                );
            }
        }
        Ok(())
    }
    #[test]
    fn node_policy_needs_local_logging_and_node_consent() {
        let mut v = view();
        v.apply_roster(roster(2, None));
        v.path = Some("test".into());
        v.logs = LogState::Ready;
        v.roster.accept_reports = true;
        assert!(v.prefs.no_logs && !v.can_upload());
        v.prefs.no_logs = false;
        assert!(v.can_upload());
        v.roster.accept_reports = false;
        assert!(!v.can_upload());
        v.roster.accept_reports = true;
        v.status = Status::Offline;
        assert!(!v.can_upload());
    }
    #[test]
    fn node_policy_controls_follow_admin_and_pending_state() -> Result<()> {
        use crate::ui::policy::Setting;
        use connect_link::{NodePolicy, PolicyResult};
        let _library = Library::init()?;
        let mut v = view();
        v.apply_roster(roster(2, None));
        let baseline = NodePolicy {
            allow_join: false,
            relay: true,
            rendezvous: true,
            reports: false,
        };
        for (w, h) in [(W, H), (MIN_W, MIN_H)] {
            v.width = w;
            v.height = h;
            v.modal = None;
            for page in [Page::Home, Page::Settings] {
                v.page = page;
                v.roster.admin = false;
                let frame = Buffer::new(null_mut(), w, h, 1.).context("memory DIB")?;
                let mut touch = Touch::default();
                Paint { c: frame.canvas(), t: &mut touch, v: &v }.main();
                ensure!(!touch.targets.iter().any(|(_, t)| matches!(t, Tap::NodeSettings | Tap::Members)));
                v.roster.admin = true;
                controls(&v, &[Tap::NodeSettings])?;
            }
            v.modal = Some(Modal::NodeSettings);
            v.policy.reset();
            let read = v.policy.begin(false).unwrap();
            controls(&v, &[Tap::Cancel])?;
            v.policy.complete(read.ticket, Some((baseline, PolicyResult::Read)));
            v.policy.toggle(Setting::Join);
            controls(&v, &[
                Tap::PolicyToggle(Setting::Join), Tap::PolicyToggle(Setting::Relay),
                Tap::PolicyToggle(Setting::Rendezvous), Tap::PolicyToggle(Setting::Reports),
                Tap::PolicyRead, Tap::PolicySave, Tap::Cancel,
            ])?;
            let save = v.policy.begin(true).unwrap();
            let frame = Buffer::new(null_mut(), w, h, 1.).context("memory DIB")?;
            let mut touch = Touch::default();
            Paint { c: frame.canvas(), t: &mut touch, v: &v }.main();
            ensure!(touch.targets.iter().all(|(_, t)| *t == Tap::Cancel));
            v.policy.complete(save.ticket, None);
            controls(&v, &[Tap::PolicyRead, Tap::Cancel])?;
        }
        Ok(())
    }
    #[test]
    fn sparse_pair_controls_do_not_capture_ip_or_stream_clicks() -> Result<()> {
        let _library = Library::init()?;
        let mut v = view();
        let d = device(2);
        let p = d.id;
        for (w, h) in [(W, H), (MIN_W, MIN_H)] {
            v.width = w;
            v.height = h;
            v.apply_roster(roster(7, Some(&[])));
            v.page_no = 5 / v.capacity();
            controls(
                &v,
                &[Tap::Connection(id(7)), Tap::Copy(id(7)), Tap::Previous],
            )?;
            v.page_no = 0;
            controls(&v, &[Tap::Connection(p), Tap::Copy(p), Tap::Next])?;
            v.modal = Some(Modal::Connect(d.clone()));
            v.prefs.auto_lan = false;
            ensure!(v.pair_choice(p).is_none());
            controls(&v, &[Tap::View(p), Tap::Share(p), Tap::Lan(p), Tap::Nearby])?;
            v.prefs.auto_lan = true;
            v.apply_roster(roster(6, None));
            v.mesh_stage(p, Some(Stage::Up(Route::V4, 22)));
            controls(&v, &[Tap::View(p), Tap::Share(p), Tap::Copy(p)])?;
            for on in [true, false] {
                v.apply_roster(roster(7, Some(if on { &[] } else { &[2] })));
                v.modal = Some(Modal::Connect(d.clone()));
                controls(
                    &v,
                    &[Tap::View(p), Tap::Share(p), Tap::Pair(p, on), Tap::Copy(p)],
                )?;
                v.modal = None;
                for hosting in [false, true] {
                    v.session = Some(Session {
                        link: Handle {
                            id: 4,
                            peer: d.clone(),
                            hosting,
                            incoming: false,
                            tx: tokio::sync::mpsc::channel(4).0,
                            guard: Default::default(),
                        },
                        phase: Phase::Running,
                        metrics: Default::default(),
                        access: v.prefs.access,
                        since: Instant::now(),
                    });
                    controls(
                        &v,
                        &[
                            Tap::Chat,
                            Tap::Swap,
                            Tap::Pair(p, on),
                            Tap::Copy(p),
                            Tap::Quick,
                        ],
                    )?;
                    if !on {
                        v.session.as_mut().unwrap().metrics = Metrics {
                            route: Route::V6,
                            rtt: 19,
                            ..Default::default()
                        };
                        v.apply_roster(roster(7, Some(&[])));
                        ensure!(v.active() && v.latency(p) == Some((Route::V6, 19)));
                        controls(&v, &[Tap::Pair(p, true), Tap::Copy(p), Tap::Chat])?;
                        v.apply_roster(roster(7, Some(&[2])));
                    }
                    v.session = None;
                }
            }
        }
        Ok(())
    }
}
