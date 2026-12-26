use super::canvas::*;
#[derive(Copy, Clone, PartialEq)]
pub enum Icon {
    Speed,
    Folder,
    Copy,
    Network,
    Settings,
    ScreenShare,
    Screens,
    Sliders,
    Sound,
    Lock,
    Update,
    Shield,
    Arrow,
    Check,
    Monitor,
    Edit,
    Chat,
    Send,
    Pad,
    Close,
    Next,
    Back,
    Power,
    Keyboard,
    Mouse,
    Expand,
    Swap,
    Link,
}
pub fn icon(c: &Canvas, i: Icon, x: i32, y: i32, t: u32) {
    let r = |a, b, w, h, n| c.border(Box2(x + a, y + b, w, h), n, t, 1.7);
    let l = |a, b, d, e| c.line(x + a, y + b, x + d, y + e, t, 1.8);
    let o = |a, b, n| c.circle(x + a, y + b, n, t);
    let a = |p, q, d, u, v| c.arc(Box2(x + p, y + q, d, d), u, v, t, 1.7);
    match i {
        Icon::Speed => {
            a(2, 3, 18, 146., 248.);
            l(11, 13, 16, 8);
            o(11, 13, 2);
            l(5, 18, 17, 18);
        }
        Icon::Folder => {
            l(2, 8, 20, 8);
            l(2, 8, 2, 5);
            l(2, 5, 9, 5);
            l(9, 5, 12, 8);
            l(20, 8, 20, 18);
            l(20, 18, 2, 18);
            l(2, 18, 2, 8);
        }
        Icon::Copy => {
            r(7, 7, 12, 13, 2);
            l(14, 3, 4, 3);
            l(4, 3, 4, 14);
        }
        Icon::Settings => {
            a(7, 7, 8, 0., 360.);
            a(3, 3, 16, 0., 360.);
            for j in 0..8 {
                let t = std::f32::consts::PI * j as f32 / 4.;
                let x = (t.cos() * 9.).round() as i32;
                let y = (t.sin() * 9.).round() as i32;
                l(11 + x, 11 + y, 11 + x + x.signum(), 11 + y + y.signum());
            }
        }
        Icon::ScreenShare => {
            r(1, 4, 20, 14, 2);
            l(11, 13, 11, 8);
            l(8, 11, 11, 8);
            l(14, 11, 11, 8);
            l(7, 21, 15, 21);
        }
        Icon::Network => {
            a(8, 1, 6, 0., 360.);
            a(1, 14, 6, 0., 360.);
            a(15, 14, 6, 0., 360.);
            l(9, 7, 5, 14);
            l(13, 7, 17, 14);
            l(7, 17, 15, 17);
        }
        Icon::Screens => {
            r(1, 3, 17, 12, 2);
            l(5, 19, 10, 19);
            l(9, 16, 9, 19);
            c.round(Box2(x + 13, y + 8, 9, 13), 2, WHITE);
            r(14, 9, 7, 11, 2);
            l(17, 18, 18, 18);
        }
        Icon::Monitor => {
            r(1, 3, 19, 13, 2);
            l(6, 20, 15, 20);
            l(10, 16, 10, 20);
        }
        Icon::Sliders => {
            for (j, p) in [(4, 7), (11, 15), (18, 9)] {
                l(2, j, p - 3, j);
                l(p + 3, j, 20, j);
                a(p - 2, j - 2, 4, 0., 360.);
            }
        }
        Icon::Sound => {
            l(2, 9, 5, 9);
            l(5, 9, 10, 5);
            l(10, 5, 10, 17);
            l(10, 17, 5, 13);
            l(5, 13, 2, 13);
            l(2, 13, 2, 9);
            a(5, 6, 10, -48., 96.);
            a(1, 2, 18, -43., 86.);
        }
        Icon::Lock => {
            r(4, 9, 14, 11, 3);
            a(6, 1, 10, 180., 180.);
            l(6, 6, 6, 9);
            l(16, 6, 16, 9);
            l(11, 13, 11, 16);
        }
        Icon::Update => {
            a(3, 3, 16, 14., 144.);
            a(3, 3, 16, 194., 144.);
            l(19, 4, 19, 8);
            l(19, 8, 15, 8);
            l(3, 18, 3, 14);
            l(3, 14, 7, 14);
        }
        Icon::Shield => {
            l(11, 2, 3, 5);
            l(11, 2, 19, 5);
            l(3, 5, 3, 11);
            l(19, 5, 19, 11);
            c.curve(
                [x + 3, y + 11, x + 3, y + 16, x + 7, y + 19, x + 11, y + 21],
                t,
                1.8,
            );
            c.curve(
                [
                    x + 19,
                    y + 11,
                    x + 19,
                    y + 16,
                    x + 15,
                    y + 19,
                    x + 11,
                    y + 21,
                ],
                t,
                1.8,
            );
            l(8, 11, 10, 13);
            l(10, 13, 14, 9);
        }
        Icon::Arrow => {
            l(3, 11, 19, 11);
            l(13, 5, 19, 11);
            l(13, 17, 19, 11);
        }
        Icon::Check => {
            l(4, 11, 9, 16);
            l(9, 16, 18, 6);
        }
        Icon::Edit => {
            l(5, 14, 15, 4);
            l(15, 4, 19, 8);
            l(19, 8, 9, 18);
            l(9, 18, 4, 19);
            l(4, 19, 5, 14);
            l(13, 6, 17, 10);
        }
        Icon::Chat => {
            r(2, 3, 18, 14, 5);
            l(5, 16, 5, 20);
            l(5, 20, 10, 17);
            o(7, 10, 1);
            o(11, 10, 1);
            o(15, 10, 1);
        }
        Icon::Send => {
            l(3, 5, 20, 2);
            l(20, 2, 16, 19);
            l(16, 19, 10, 12);
            l(10, 12, 3, 5);
            l(10, 12, 20, 2);
            l(10, 12, 10, 17);
        }
        Icon::Pad => {
            r(1, 5, 20, 13, 6);
            l(5, 11, 10, 11);
            l(7, 9, 7, 13);
            o(14, 12, 1);
            o(17, 10, 1);
        }
        Icon::Close => {
            l(5, 5, 17, 17);
            l(5, 17, 17, 5);
        }
        Icon::Next => {
            l(8, 5, 14, 11);
            l(14, 11, 8, 17);
        }
        Icon::Back => {
            l(14, 5, 8, 11);
            l(8, 11, 14, 17);
        }
        Icon::Power => {
            a(3, 4, 16, -55., 290.);
            l(11, 2, 11, 10);
        }
        Icon::Keyboard => {
            r(1, 5, 20, 13, 2);
            for j in [9, 12] {
                for k in [5, 9, 13, 17] {
                    o(k, j, 1);
                }
            }
            l(7, 15, 15, 15);
        }
        Icon::Mouse => {
            r(4, 1, 14, 20, 7);
            l(11, 5, 11, 9);
        }
        Icon::Expand => {
            for (p, q, s, v) in [
                (3, 3, 1, 1),
                (19, 3, -1, 1),
                (19, 19, -1, -1),
                (3, 19, 1, -1),
            ] {
                l(p, q, p + s * 5, q);
                l(p, q, p, q + v * 5);
            }
        }
        Icon::Swap => {
            l(3, 7, 18, 7);
            l(14, 3, 18, 7);
            l(18, 15, 3, 15);
            l(7, 19, 3, 15);
        }
        Icon::Link => {
            a(2, 8, 12, 34., 210.);
            a(9, 1, 12, 212., 212.);
            l(7, 15, 15, 7);
        }
    }
}
pub fn logo(c: &Canvas, x: i32, y: i32, inverted: bool) {
    let (a, b) = if inverted {
        (WHITE, MINT)
    } else {
        (0xff3349ef, 0xff738fff)
    };
    // Two crossing, open links, also used for the window and notification icon.
    c.arc(Box2(x + 2, y + 8, 16, 16), 48., 264., a, 4.8);
    c.arc(Box2(x + 14, y + 4, 16, 16), 228., 264., b, 4.8);
    c.line(x + 11, y + 19, x + 21, y + 9, a, 4.8);
}
pub fn machine(c: &Canvas, x: i32, y: i32, local: bool) {
    let outline = if local { 0xff323a57 } else { 0xff353956 };
    let (top, base, shine) = if local {
        (0xff9ce0ff, 0xff4f60ff, 0xff4853f8)
    } else {
        (0xffe9bdff, 0xff7561fa, 0xff6954e2)
    };
    let b = |a, b, w, h| Box2(x + a, y + b, w, h);
    c.round(b(4, 39, 41, 3), 2, 0x0f272d4d);
    if local {
        c.gradient(b(20, 30, 10, 9), 1, 0xffa4aac4, 0xffe6e9f1);
        c.round(b(12, 38, 26, 2), 1, 0xff929ab3);
    }
    let yy = if local { 6 } else { 8 };
    let xx = if local { 2 } else { 4 };
    let ww = 50 - 2 * xx;
    c.round(b(xx, yy, ww, 28), 4, outline);
    let r = b(xx + 2, yy + 2, ww - 4, 24);
    c.gradient(r, 2, top, base);
    c.clip(b(xx + 2, yy + 4, ww - 4, 21));
    c.curve(
        [
            x + 2,
            y + yy + 28,
            x + 21,
            y + yy + 27,
            x + 16,
            y + yy + 6,
            x + 46,
            y + yy + 9,
        ],
        0x7cffffff,
        7.,
    );
    c.curve(
        [
            x + 1,
            y + yy + 33,
            x + 30,
            y + yy + 24,
            x + 25,
            y + yy + 4,
            x + 50,
            y + yy + 22,
        ],
        shine,
        10.,
    );
    c.curve(
        [
            x + 2,
            y + yy + 30,
            x + 20,
            y + yy + 34,
            x + 27,
            y + yy + 18,
            x + 49,
            y + yy + 16,
        ],
        0x6796e5ff,
        6.,
    );
    c.reset();
    if !local {
        c.round(b(0, 35, 50, 4), 2, 0xffa7adc6);
        c.round(b(1, 35, 48, 2), 1, 0xffd9ddeb);
        c.round(b(20, 35, 10, 2), 1, 0xff858fae);
    }
}
pub fn server(c: &Canvas, x: i32, y: i32) {
    for j in [1, 0] {
        let yy = y + 7 + j * 16;
        c.round(Box2(x + 4, yy + 2, 42, 14), 4, 0x142c3657);
        c.gradient(Box2(x + 4, yy, 42, 14), 4, 0xffb2bbd3, 0xff68738e);
        c.round(Box2(x + 5, yy + 2, 40, 11), 3, 0xff424e6c);
        c.circle(x + 11, yy + 7, 2, 0xff88f4cd);
        for i in 0..4 {
            c.round(Box2(x + 27 + i * 4, yy + 5, 2, 5), 1, 0xffa3b2cf);
        }
    }
}
pub fn avatar(c: &Canvas, x: i32, y: i32, d: i32, name: &str, rgb: u32) {
    c.round(Box2(x, y, d, d), d / 3, rgb);
    let first = name
        .chars()
        .next()
        .unwrap_or('C')
        .to_uppercase()
        .take(1)
        .collect::<String>();
    c.center(
        Box2(x, y - 1, d, d),
        &first,
        (d * 45 / 100).max(13),
        true,
        if rgb == DARK { WHITE } else { ACCENT },
    );
}
