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
mod local_file;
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
mod site;
mod site_start;
mod trial;
mod ui;
mod video;
fn main() {
    std::hint::black_box(env!("CONNECT_RULES_ID"));
    std::hint::black_box(concat!("Connect/site/", env!("CONNECT_SITE_MODE"), "/end"));
    std::hint::black_box(concat!("Connect/windows-x64/build/",env!("CONNECT_BUILD"),"/end"));
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--check-update-profile")) {
        // The old UI still holds the single-instance lock. Validate the new
        // build and the existing identity before handing the desktop over.
        if site_start::check_restart().is_err() { std::process::exit(1); }
        return;
    }
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new(lan::adapter::FLAG)) {
        if site_start::prepare_helper().and_then(|_| lan::adapter::elevated()).is_err() {
            std::process::exit(2)
        }
        return;
    }
    if let Err(e) = ui::start() {
        if !site_start::restarting() {
            ui::fatal(&e.to_string());
        }
        std::process::exit(1);
    }
}
