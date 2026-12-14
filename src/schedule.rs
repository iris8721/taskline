use crate::{
    Event, Sender, gpu::Graphics, hardware::Hardware, process::Metadata, sampler::Sampler,
    traffic::Traffic,
};
use std::{
    sync::mpsc::{Receiver, RecvTimeoutError},
    time::{Duration, Instant},
};

pub enum Request {
    Refresh,
    Speed(usize),
    Minimized(bool),
    Commands(bool),
    Stop,
}

#[derive(Default)]
struct Cadence {
    mode: usize,
    minimized: bool,
    average_us: u64,
    failures: u32,
}
impl Cadence {
    fn update(&mut self, work: Duration, ok: bool) -> u64 {
        if !ok {
            self.failures = (self.failures + 1).min(5);
        } else {
            self.failures = 0;
            let us = work.as_micros().min(80_000) as u64;
            self.average_us = if self.average_us == 0 || us > self.average_us {
                us
            } else {
                (self.average_us * 3 + us) / 4
            };
        }
        self.delay()
    }
    fn delay(&self) -> u64 {
        if self.minimized {
            return 4000;
        }
        if self.failures > 0 {
            return 250 << (self.failures - 1);
        }
        match self.mode {
            1 => 500,
            2 => 1000,
            3 => 4000,
            _ => (self.average_us / 20).clamp(500, 4000).div_ceil(100) * 100,
        }
    }
}

pub fn collect(sender: Sender, events: Receiver<Request>) {
    let mut sampler = Sampler::default();
    let mut hardware = Hardware::default();
    let mut graphics = Graphics::default();
    let mut traffic = Traffic::default();
    let mut meta = Metadata::default();
    let mut classifier = crate::classify::Classifier::default();
    let mut cadence = Cadence::default();
    loop {
        let start = Instant::now();
        let mut frame = sampler.sample();
        if let Ok(s) = &mut frame {
            hardware.sample(s);
            graphics.sample(s);
            traffic.sample(s);
            meta.sample(s);
            classifier.sample(s);
        }
        let interval = if frame.as_ref().is_ok_and(|s| s.at_ms == 0) {
            cadence.delay()
        } else {
            cadence.update(start.elapsed(), frame.is_ok())
        };
        if let Ok(s) = &mut frame {
            s.telemetry.interval_ms = interval;
        }
        if !sender.send(Event::Sample(frame.map(std::sync::Arc::new))) {
            break;
        }
        let mut deadline = (start + Duration::from_millis(interval))
            .max(Instant::now() + Duration::from_millis(80));
        loop {
            match events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Err(RecvTimeoutError::Disconnected) | Ok(Request::Stop) => return,
                Err(RecvTimeoutError::Timeout) => break,
                Ok(Request::Speed(n)) => cadence.mode = n,
                Ok(Request::Commands(value)) => {
                    meta.set_commands(value);
                    deadline = Instant::now() + Duration::from_millis(150);
                    continue;
                }
                Ok(Request::Refresh) => {
                    deadline = (start + Duration::from_millis(100)).max(Instant::now());
                    continue;
                }
                Ok(Request::Minimized(m)) => {
                    cadence.minimized = m;
                    if !m {
                        deadline = Instant::now();
                        continue;
                    }
                }
            }
            deadline = start + Duration::from_millis(cadence.delay());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn adaptive_sampling_caps_cost_recovers_and_respects_fixed_modes() {
        let mut c = Cadence::default();
        let ms = Duration::from_millis;
        assert_eq!(c.update(ms(1), true), 500);
        assert_eq!(c.update(ms(75), true), 3800);
        assert_eq!(c.update(ms(500), true), 4000);
        for _ in 0..32 {
            c.update(ms(4), true);
        }
        assert_eq!(c.delay(), 500);
        c.mode = 2;
        assert_eq!(c.update(ms(85), true), 1000);
        assert_eq!(c.update(ms(1), false), 250);
        assert_eq!(c.update(ms(1), false), 500);
        c.minimized = true;
        assert_eq!(c.update(ms(2), true), 4000);
        c.minimized = false;
        assert_eq!(c.delay(), 1000);
    }
}
