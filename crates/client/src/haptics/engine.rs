


use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::time::Duration;
use tokio::{net::TcpStream, time::timeout};

// Optional, explicit local adapter. No vendor login, browser session, or network listener.
fn adapter_port() -> Option<u16> {
    std::env::var("CONNECT_HAPTICS_PORT").ok()?.parse::<u16>().ok().filter(|p| *p >= 1024)
}
async fn open() -> Result<connect_link::Wire<TcpStream>> {
    let port = adapter_port().context("local haptics adapter disabled")?;
    let stream = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).await?;
    stream.set_nodelay(true)?;
    Ok(connect_link::Wire::with_limit(stream, 256 * 1024))
}

use super::{Pulse, Window};
use serde_json::value::RawValue;

#[derive(Deserialize)]
struct RawEvent<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(borrow)]
    payload: &'a RawValue,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Diagnostic<'a> {
    motor_sample_rate_hz: f64,
    #[serde(borrow)]
    waves: Channels<'a>,
}
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Channels<'a> {
    #[serde(borrow)]
    grip_left_out: Option<&'a RawValue>,
    #[serde(borrow)]
    grip_right_out: Option<&'a RawValue>,
    #[serde(borrow)]
    trigger_left_out: Option<&'a RawValue>,
    #[serde(borrow)]
    trigger_right_out: Option<&'a RawValue>,
    #[serde(borrow)]
    grip_out: Option<&'a RawValue>,
    #[serde(borrow)]
    trigger_out: Option<&'a RawValue>,
}


fn read_tail(raw: Option<&RawValue>, dest: &mut [i16]) -> Option<usize> {
    let Some(raw) = raw else { return Some(0) };
    let array = raw.get().strip_prefix('[')?.strip_suffix(']')?.trim();
    if array.is_empty() {
        return Some(0);
    }
    let mut count = 0;
    for (place, entry) in dest.iter_mut().rev().zip(array.rsplit(',')) {
        let x = entry.trim().parse::<f32>().ok()?;
        if !x.is_finite() || x.abs() > 2.0 {
            return None;
        }
        *place = (x.clamp(-1., 1.) * 32767.).round() as i16;
        count += 1;
    }
    Some(count)
}
fn motors(text: &str, trigger: bool) -> Option<Window> {
    let event: RawEvent = serde_json::from_str(text).ok()?;
    if event.kind != "diagnostics.wave.snapshot" {
        return None;
    }
    let data: Diagnostic = serde_json::from_str(event.payload.get()).ok()?;
    if data.motor_sample_rate_hz != 1000. {
        return None;
    }
    let w = data.waves;
    let fields = [
        w.grip_left_out.or(w.grip_out),
        w.grip_right_out.or(w.grip_out),
        w.trigger_left_out.or(w.trigger_out),
        w.trigger_right_out.or(w.trigger_out),
    ];
    let mut result = Window::default();
    for (samples, p) in result
        .wave
        .iter_mut()
        .zip(fields)
        .take(if trigger { 4 } else { 2 })
    {
        result.len = result.len.max(read_tail(p, samples)?);
    }
    (result.len > 0).then_some(result)
}

#[test]
fn adapter_respects_trigger_opt_in_and_sample_rate() {
    let data = r#"{"type":"diagnostics.wave.snapshot","payload":{"motorSampleRateHz":1000,"waves":{"gripOut":[0.3],"triggerOut":[0.8]}}}"#;
    assert!(motors(data, false).unwrap().wave[2].iter().all(|&v| v == 0));
    assert!(motors(data, true).unwrap().wave[2].iter().any(|&v| v > 0));
    assert!(motors(&data.replace("1000", "4000"), true).is_none());
}

#[cfg(test)]
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Wave {
    grip_left_out: Vec<f32>,
    grip_right_out: Vec<f32>,
    trigger_left_out: Vec<f32>,
    trigger_right_out: Vec<f32>,
    grip_out: Vec<f32>,
    trigger_out: Vec<f32>,
}
#[cfg(test)]
#[derive(Deserialize)]
struct Payload {
    waves: Option<Wave>,
}
#[cfg(test)]
#[derive(Deserialize)]
struct Event<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    payload: Option<Payload>,
}
#[cfg(test)]
impl Wave {
    fn channels(&self) -> [&[f32]; 4] {
        fn select<'a>(p: &'a [f32], default: &'a [f32]) -> &'a [f32] {
            if p.is_empty() { default } else { p }
        }
        [
            select(&self.grip_left_out, &self.grip_out),
            select(&self.grip_right_out, &self.grip_out),
            select(&self.trigger_left_out, &self.trigger_out),
            select(&self.trigger_right_out, &self.trigger_out),
        ]
    }
}
#[cfg(test)]
fn extract(text: &str) -> Option<Wave> {
    let event: Event = serde_json::from_str(text).ok()?;
    if event.kind != "diagnostics.wave.snapshot" {
        return None;
    }
    event.payload?.waves
}

use super::Seat;
use std::time::Instant;
use tokio::sync::watch;
pub struct Feed {
    pub seat: Seat,
    job: tokio::task::JoinHandle<()>,
    rx: watch::Receiver<(Instant, Instant, Pulse)>,
}
impl Drop for Feed {
    fn drop(&mut self) {
        self.job.abort();
    }
}
impl Feed {
    pub fn start(seat: Seat) -> Self {
        let (tx, rx) = watch::channel((Instant::now(), Instant::now(), Pulse::default()));
        let job = tokio::spawn(async move {
            while !tx.is_closed() {
                if engine_present() {
                    let _ = stream(&tx, seat.period, seat.trigger).await;
                }
                tokio::time::sleep(Duration::from_secs(6)).await;
            }
        });
        Self { seat, job, rx }
    }
    pub async fn next(&mut self) -> Option<(Instant, Pulse)> {
        self.timed().await.map(|(at, _, pulse)| (at, pulse))
    }
    pub async fn timed(&mut self) -> Option<(Instant, Instant, Pulse)> {
        self.rx.changed().await.ok()?;
        Some(*self.rx.borrow_and_update())
    }
}
pub(super) fn engine_present() -> bool {
    adapter_port().is_some()
}
async fn stream(
    tx: &watch::Sender<(Instant, Instant, Pulse)>,
    period: u8,
    trigger: bool,
) -> Result<()> {
    let mut source = timeout(Duration::from_secs(3), open()).await??;
    let mut previous = Window::default();
    let mut release = 0;
    let mut due = Instant::now();
    let mut held = Pulse::default();
    let mut sampled = due;
    let mut count = 0u32;
    let mut start = Instant::now();
    while !tx.is_closed() {
        let msg = timeout(Duration::from_secs(5), source.bytes()).await??;
        let text = std::str::from_utf8(&msg)?;
        let now = Instant::now();
        if now.duration_since(start) >= Duration::from_secs(1) {
            start = now;
            count = 0;
        }
        count += 1;
        ensure!(count < 500);
        let Some(data) = motors(text, trigger) else {
            continue;
        };
        let (pulse, age) = data.timed(&previous);
        previous = data;
        if pulse.0.iter().max() >= held.0.iter().max() {
            sampled = now.checked_sub(age).unwrap_or(now);
        }
        held = held.merge(pulse);
        if now < due {
            continue;
        }
        if !held.is_zero() {
            release = 2
        } else if release > 0 {
            release -= 1
        } else {
            continue;
        }
        tx.send_replace((now, sampled, held));
        held = Pulse::default();
        due = now + Duration::from_millis(period.saturating_sub(1) as u64);
        if tx.is_closed() {
            break;
        }
    }
    Ok(())
}
