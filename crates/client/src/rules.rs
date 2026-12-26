// Pure decisions used by the client and checked directly by verification/verify.py.
// Keep these small so the verification step can use their exact Rust bodies.
pub fn input_allowed(
    active: bool,
    host: bool,
    paired: bool,
    consent: bool,
    fresh: bool,
    received: u64,
    current: u64,
) -> bool {
    active && host && paired && consent && fresh && received == current
}

pub fn media_allowed(udp: bool, tcp: bool, relay: bool, elapsed_ms: u64, grace_ms: u64) -> bool {
    udp || tcp || (relay && elapsed_ms >= grace_ms)
}

pub fn tcp_preferred(
    udp_direct: bool, udp_lan: bool, radio: bool, tcp_live: bool, udp_ms: u32, tcp_ms: u32,
) -> bool {
    let competitive = if tcp_ms <= 5 { true } else { udp_ms >= tcp_ms - 5 };
    tcp_live && !udp_lan && (!udp_direct || (radio && competitive))
}

pub fn nearby_allowed(
    requested: bool, agreed: bool, peer: bool, lan: bool, stopped: bool,
) -> bool {
    requested && agreed && peer && !lan && !stopped
}

pub fn mapping_allowed(
    private_address: bool,
    stopped: bool,
    own_interface: bool,
    private_gateway: bool,
) -> bool {
    private_address && !stopped && own_interface && private_gateway
}

pub fn bounded(auto: u32, manual: u32, local: u32, peer: u32, maximum: u32) -> u32 {
    let requested = if manual == 0 { auto } else { manual };
    let a = if requested < local { requested } else { local };
    let b = if a < peer { a } else { peer };
    if b < maximum { b } else { maximum }
}

pub fn budget(old: u32, floor: u32, ceiling: u32, congested: bool, stable: bool) -> u32 {
    let lower = if floor < ceiling { floor } else { ceiling };
    let a = if old > ceiling { ceiling } else { old };
    let base = if a < lower { lower } else { a };
    if congested {
        let reduced = base - base / 4;
        if reduced < lower { lower } else { reduced }
    } else if stable {
        let step = base / 12;
        let plus = if step == 0 { 1u32 } else { step };
        if ceiling - base < plus {
            ceiling
        } else {
            base + plus
        }
    } else {
        base
    }
}

pub fn install_allowed(
    valid_signature: bool,
    valid_content: bool,
    idle: bool,
    installed: u64,
    offered: u64,
) -> bool {
    valid_signature && valid_content && idle && offered > installed
}

pub fn slot_allowed(occupied: u8, index: u32) -> bool {
    index < 4 && (occupied & (1u8 << index)) == 0
}

pub fn motor_allowed(granted: bool, focused: bool, requested: u32, attached: u32) -> bool {
    granted && focused && requested != 0 && requested == attached
}

pub fn fresh(now: u64, stamp: u64) -> bool {
    stamp != 0 && stamp <= now && now - stamp < 1300
}

pub fn chat_send(
    clicked: bool,
    enter: bool,
    modifier: bool,
    composing: bool,
    has_text: bool,
) -> bool {
    (clicked || (enter && !modifier)) && !composing && has_text
}

pub fn panel_pauses_input(host: bool, disconnect: bool) -> bool {
    !host || disconnect
}

pub fn log_upload_allowed(online: bool, approved: bool, ready: bool, idle: bool) -> bool {
    online && approved && ready && idle
}

pub fn receipt_accepted(accepted: bool, matches_package: bool) -> bool {
    accepted && matches_package
}

pub fn tunnel_allowed(
    active: bool,
    agreed: bool,
    source: u32,
    dest: u32,
    sender: u32,
    receiver: u32,
    loopback: bool,
) -> bool {
    active && agreed && sender != receiver && source == sender && dest == receiver && !loopback
}

pub fn effect_hold(requested: u32, enhanced: bool, stop: bool) -> u32 {
    let cap = if enhanced { 26u32 } else { 12u32 };
    if stop {
        0
    } else if requested > cap {
        cap
    } else {
        requested
    }
}

pub fn trial_allowed(
    host: bool,
    sound: bool,
    pads: bool,
    share: bool,
    stopped: bool,
    shield: bool,
) -> bool {
    host && sound && pads && share && !stopped && !shield
}

pub fn disconnect_confirmed(active: bool, open: bool, prompt: bool, requested: bool) -> bool {
    active && open && prompt && requested
}

pub fn effects_allowed(sound: bool, pads: bool, publish: bool, bound: bool) -> bool {
    sound && pads && publish && bound
}
