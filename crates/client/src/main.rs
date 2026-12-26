#![windows_subsystem = "windows"]
#![allow(dead_code)]
mod audio;
mod controller;
mod diagnostics;
mod engine;
mod haptics;
mod input;
mod install;
mod lan;
mod media;
mod model;
mod net;
mod node_udp;
mod path_check;
mod pads;
mod peer_latency;
#[cfg(test)]
mod pattern;
mod playout;
mod quality;
mod rules;
mod session;
mod trial;
mod ui;
mod video;
fn main() {
    std::hint::black_box(env!("CONNECT_RULES_ID"));
    std::hint::black_box(concat!("Connect/windows-x64/build/",env!("CONNECT_BUILD"),"/end"));
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new(lan::adapter::FLAG)) {
        if lan::adapter::elevated().is_err() {
            std::process::exit(2)
        }
        return;
    }
    if let Err(e) = ui::start() {
        ui::fatal(&e.to_string())
    }
}
