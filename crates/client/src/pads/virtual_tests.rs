//! Local-only verification with a newly allocated virtual Xbox controller.
//! Never actuate a physical controller, and never use guessed device indices.
use super::*;
use std::ffi::CStr;

fn backend(reader: &Reader) -> Option<u8> {
    let path = unsafe { SDL_GetGamepadPath(reader.ptr) };
    if path.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(path) }
        .to_str()
        .ok()?
        .strip_prefix("XInput#")?
        .parse()
        .ok()
}

#[test]
#[ignore = "ViGEm neutral controller, no real gamepads or game sessions"]
fn xbox_roundtrip() -> Result<()> {
    let _lock = EXCLUSIVE.lock().unwrap_or_else(|e| e.into_inner());
    let _only = crate::trial::Link::connect(true).context("Connect host session active")?;
    let mut pads = Physical::open()?;
    for _ in 0..10 {
        pads.update(true);
        thread::sleep(Duration::from_millis(32));
    }
    let known: Vec<_> = pads.0.iter().flatten().map(|d| d.id).collect();
    let before = occupied();
    ensure!(before.count_ones() < 4 && known.len() < 4);
    let mut vpad = Target::open(before)?;
    let slot = vpad.slot;
    let start = Instant::now();
    let id = loop {
        pads.update(true);
        let mut found = pads.0.iter().flatten().filter(|d| !known.contains(&d.id));
        if let Some(d) = found.next() {
            ensure!(found.next().is_none());
            ensure!(unsafe {
                SDL_GetGamepadVendor(d.ptr) == 0x045e && SDL_GetGamepadProduct(d.ptr) == 0x028e
            });
            eprintln!(
                "connect-pad: independent slot={}, native slot match={}, grip={}",
                before & (1 << slot) == 0,
                backend(d) == Some(slot),
                d.grip
            );
            break d.id;
        }
        ensure!(
            start.elapsed() < Duration::from_secs(3),
            "controller not detected"
        );
        thread::sleep(Duration::from_millis(20));
    };
    let mut last = 0;
    let mut changes = 0;
    let mut recognized = 0;
    for small in [0, 880, -720, 1270, -1450, 0] {
        // Below XInput's normal left-stick deadzone. No buttons or triggers.
        let state = Pad {
            axes: [small, 0, 0, 0],
            ..Default::default()
        };
        vpad.set(state)?;
        for round in 0..24 {
            pads.update(false);
            let d = pads
                .0
                .iter()
                .flatten()
                .find(|d| d.id == id)
                .context("lost controller")?;
            let mut x = XINPUT_STATE::default();
            ensure!(unsafe { XInputGetState(slot.into(), &mut x) } == 0);
            if last != x.dwPacketNumber {
                changes += 1;
                last = x.dwPacketNumber;
            }
            let axis = d.state().axes[0];
            if axis.abs_diff(small) < 120 {
                recognized += 1;
                break;
            }
            if round == 23 {
                eprintln!(
                    "virtual test offset missed: expected {small}, XInput and reader agree {}",
                    x.Gamepad.sThumbLX == axis
                );
            }
            thread::sleep(Duration::from_millis(4));
        }
    }
    eprintln!("connect-pad: neutral offsets seen {recognized}/6 report changes {changes}");
    ensure!(changes >= 4);
    let d = pads.0.iter_mut().flatten().find(|d| d.id == id).unwrap();
    ensure!(
        backend(d) == Some(slot) && occupied() == before | (1 << slot),
        "not sending to ambiguous target"
    );
    for (n, pulse) in [
        Pulse([70, 26, 0, 0]),
        Pulse([29, 81, 0, 0]),
        Pulse::default(),
    ]
    .into_iter()
    .enumerate()
    {
        ensure!(d.actuate(pulse));
        let deadline = Instant::now() + Duration::from_millis(90);
        let mut ok = false;
        while Instant::now() < deadline {
            if let Some(r) = vpad.poll(0) {
                if r.large.abs_diff(pulse.0[0]) <= 1 && r.small.abs_diff(pulse.0[1]) <= 1 {
                    ok = true;
                    break;
                }
            }
            thread::sleep(Duration::from_millis(1));
        }
        ensure!(ok, "virtual actuator missed report {n}");
    }
    eprintln!("connect-pad: two distinct motor levels and stop accepted on the same slot");
    drop(vpad);
    ensure!(recognized == 6);
    Ok(())
}
#[test]
fn no_guessed_output_slots() {
    for (p, index) in [
        ("XInput#0", 0),
        ("XInput#1", 1),
        ("XInput#2", 2),
        ("XInput#3", 3),
    ] {
        assert_eq!(Reader::xbox_slot(p), Some(index));
    }
    for p in [
        "XInput#01",
        "XInput#-1",
        "XInput#4",
        "some XInput#0",
        "",
        "XInput#0 USB",
    ] {
        assert_eq!(Reader::xbox_slot(p), None);
    }
}
