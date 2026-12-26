//! Only the left/right trigger effect fields of SDL's DS5EffectsState_t.
//! SDL handles USB / Bluetooth framing. Never change lights, audio or profile.
//! Layout: libsdl-org/SDL test/testcontroller.c and DS4Windows TriggerLabEffectEncoder.
use sdl3_sys::everything::{SDL_Gamepad, SDL_SendGamepadEffect};

fn zone(level: u8) -> [u8; 11] {
    let mut effect = [0u8; 11];
    if level < 8 {
        effect[0] = 0x05;
        return effect;
    }
    // Keep travel free at rest. Vibration only, no weapon stops or hard wall.
    effect[0] = 0x26;
    effect[1..3].copy_from_slice(&0x03feu16.to_le_bytes());
    let strength = (1 + u32::from(level.min(140)) * 4 / 140).min(5);
    let mut zones = 0u32;
    for i in 1..10 {
        zones |= (strength - 1) << (3 * i);
    }
    effect[3..7].copy_from_slice(&zones.to_le_bytes());
    effect[9] = 15 + level.min(140) / 8;
    effect
}
fn packet(left: u8, right: u8) -> [u8; 47] {
    let mut report = [0; 47];
    report[0] = 0x0c;
    report[10..21].copy_from_slice(&zone(right));
    report[21..32].copy_from_slice(&zone(left));
    report
}
pub(super) fn send(ptr: *mut SDL_Gamepad, left: u8, right: u8) -> bool {
    let report = packet(left, right);
    unsafe { SDL_SendGamepadEffect(ptr, report.as_ptr().cast(), report.len() as i32) }
}
// Only an explicit Off releases an adaptive effect. A transient failure must
// not turn into a long wait on removal or affect the normal feedback path.
fn release_with(
    mut off: impl FnMut() -> bool,
    mut connected: impl FnMut() -> bool,
    mut pause: impl FnMut(),
) -> bool {
    for attempt in 0..3 {
        if off() {
            return true;
        }
        if attempt == 2 || !connected() {
            break;
        }
        pause();
        if !connected() {
            break;
        }
    }
    false
}
pub(super) fn release(ptr: *mut SDL_Gamepad) -> bool {
    release_with(
        || send(ptr, 0, 0),
        || unsafe { sdl3_sys::everything::SDL_GamepadConnected(ptr) },
        || std::thread::sleep(std::time::Duration::from_millis(1)),
    )
}
#[test]
fn bounded_off_retries_without_hardware() {
    for (success_at, expected) in [(1, true), (2, true), (3, true), (4, false)] {
        let (mut calls, mut pauses) = (0, 0);
        let ok = release_with(
            || {
                calls += 1;
                calls == success_at
            },
            || true,
            || pauses += 1,
        );
        assert_eq!(
            (ok, calls, pauses),
            (expected, success_at.min(3), success_at.min(3) - 1)
        );
    }
    let mut calls = 0;
    assert!(!release_with(
        || {
            calls += 1;
            false
        },
        || false,
        || panic!("disconnected")
    ));
    assert_eq!(calls, 1);
    let mut polls = 0;
    assert!(!release_with(
        || {
            calls += 1;
            false
        },
        || {
            polls += 1;
            polls == 1
        },
        || {}
    ));
    assert_eq!(calls, 2);
}
#[test]
fn channel_isolation_and_release() {
    for level in 8..=255 {
        let left = packet(level, 0);
        assert_eq!(left[0], 12);
        assert_eq!(left[10], 5);
        assert_eq!(left[21], 0x26);
        let right = packet(0, level);
        assert_eq!(right[10..21], left[21..32]);
        assert_eq!(right[21], 5);
        for x in [left, right] {
            assert!(x[1..10].iter().chain(x[32..].iter()).all(|&a| a == 0));
        }
    }
    let off = packet(0, 0);
    assert_eq!([off[10], off[21]], [5, 5]);
}
