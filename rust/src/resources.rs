//! One host budget for all project actors. Never change durable playback, task
//! ownership or the user's parallelism limit in response to transient pressure.
use std::{fs, sync::Arc, time::Duration};
use tokio::sync::watch;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Pressure {
    Healthy,
    Marginal,
    High,
    Critical,
    Unknown,
}

fn stall(text: &str, kind: &str) -> Option<f32> {
    let mut fields = text.lines().map(str::split_ascii_whitespace)
        .find(|fields| fields.clone().next() == Some(kind))?;
    fields.find_map(|field| field.strip_prefix("avg10="))?.parse().ok()
}

fn classify(mem: &str, memory_psi: &str, cpu_psi: &str) -> Pressure {
    let kib = |name| mem.lines().find_map(|line| {
        let mut words = line.split_ascii_whitespace();
        if words.next()? != name { return None; }
        let value = words.next()?.parse::<u64>().ok()?;
        (words.next()? == "kB").then_some(value)
    });
    let (Some(total), Some(available)) = (kib("MemTotal:"), kib("MemAvailable:")) else {
        return Pressure::Unknown;
    };
    if total == 0 || available > total { return Pressure::Unknown; }
    // Reclaimable cache counts as available. Full zram alone is not an emergency.
    let reserve = (total / 5).min(6 * 1024 * 1024);
    let full = stall(memory_psi, "full").unwrap_or_default();
    let some = stall(memory_psi, "some").unwrap_or_default();
    let cpu = stall(cpu_psi, "some").unwrap_or_default();
    if available <= reserve / 2 || full >= 10.0 || some >= 20.0 {
        Pressure::Critical
    } else if available <= reserve || full >= 3.0 || some >= 8.0 || cpu >= 75.0 {
        Pressure::High
    } else if available < reserve * 4 / 3 || full >= 1.5 || some >= 4.0 || cpu >= 50.0 {
        Pressure::Marginal
    } else {
        Pressure::Healthy
    }
}

fn sample() -> Pressure {
    classify(
        &fs::read_to_string("/proc/meminfo").unwrap_or_default(),
        &fs::read_to_string("/proc/pressure/memory").unwrap_or_default(),
        &fs::read_to_string("/proc/pressure/cpu").unwrap_or_default(),
    )
}

#[derive(Default)]
pub(crate) struct State {
    // The oldest `running` entries are allowed through the native turn gate.
    tasks: Vec<Uuid>,
    running: usize,
    throttled: bool,
    delay: u8,
    sampled: bool,
    pub(crate) recoveries: u64,
}

impl State {
    pub(crate) fn held(&self, task: Uuid) -> bool {
        self.tasks[self.running..].contains(&task)
    }

    fn update(&mut self, pressure: Pressure) -> bool {
        self.sampled = true;
        let before = (self.throttled, self.running);
        match pressure {
            Pressure::Critical | Pressure::High => {
                self.throttled = true;
                self.delay = 10;
                self.running = if pressure == Pressure::Critical { 0 } else { self.running.div_ceil(2) };
            }
            Pressure::Unknown => {
                // Lack of a memory reading cannot authorize unbounded fan-out.
                self.running = self.tasks.len().min(1);
                self.throttled = self.running != 0;
                self.delay = 10;
            }
            Pressure::Marginal if self.throttled => self.delay = 10,
            Pressure::Healthy | Pressure::Marginal => {
                self.delay = self.delay.saturating_sub(1);
                if self.delay == 0 {
                    if self.running < self.tasks.len() {
                        self.running += 1;
                        self.delay = if self.throttled { 5 } else { 2 };
                    } else {
                        self.throttled = false;
                    }
                }
            }
        }
        if before.0 && !self.throttled { self.recoveries += 1; }
        before != (self.throttled, self.running)
    }
}

#[derive(Clone)]
pub(crate) struct Gate(Arc<watch::Sender<State>>);

impl Default for Gate {
    fn default() -> Self { Self(Arc::new(watch::channel(State::default()).0)) }
}

impl Gate {
    pub(crate) fn start() -> Self {
        let gate = Self::default();
        gate.sample(sample());
        let weak = Arc::downgrade(&gate.0);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let Some(sender) = weak.upgrade() else { break };
                Gate(sender).sample(sample());
            }
        });
        gate
    }

    pub(crate) fn sample(&self, pressure: Pressure) {
        self.0.send_if_modified(|state| {
            let changed = state.update(pressure);
            if changed && (state.throttled || state.running == state.tasks.len()) {
                eprintln!("Trackr resources: {pressure:?}, runnable {}/{}, admissions held: {}",
                    state.running, state.tasks.len(), state.throttled);
            }
            changed
        });
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<State> { self.0.subscribe() }
    pub(crate) fn throttled(&self) -> bool { self.0.borrow().throttled }
    pub(crate) fn held(&self, task: Uuid) -> bool { self.0.borrow().held(task) }

    pub(crate) fn enter(&self, task: Uuid) -> Seat {
        self.0.send_if_modified(|state| {
            state.tasks.push(task);
            if !state.throttled && state.delay == 0 {
                state.running += 1;
                if state.sampled { state.delay = 2; }
            }
            // Only the new future needs to see its initial state.
            false
        });
        Seat(self.clone(), task)
    }
}

/// Bound to an executor future, not to the roster or a database snapshot.
pub(crate) struct Seat(Gate, Uuid);

impl Drop for Seat {
    fn drop(&mut self) {
        let Self(gate, task) = self;
        gate.0.send_if_modified(|state| {
            let index = state.tasks.iter().position(|id| id == task).expect("registered seat");
            state.tasks.remove(index);
            // Do not promote a held peer just because a runnable task finished.
            if index < state.running { state.running -= 1; }
            false
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Pressure::*;

    #[test]
    fn resource_pressure_uses_available_memory_and_stalls_not_free_swap() {
        let mem = |gib| format!("MemTotal: 33554432 kB\nMemAvailable: {} kB\nSwapFree: 0 kB", gib * 1048576);
        assert_eq!(classify(&mem(12), "", ""), Healthy);
        assert_eq!(classify(&mem(6), "", ""), High);
        assert_eq!(classify(&mem(3), "", ""), Critical);
        assert_eq!(classify(&mem(7), "", ""), Marginal);
        assert_eq!(classify(&mem(12), "some avg10=11.00\nfull avg10=10.01", ""), Critical);
        assert_eq!(classify(&mem(12), "", "some avg10=75.20 avg60=0.00"), High);
        assert_eq!(classify("MemFree: 123 kB", "", ""), Unknown);
    }

    #[test]
    fn resource_pressure_sheds_newest_then_recovers_one_at_a_time() {
        let gate = Gate::default();
        gate.sample(Healthy);
        let [a,b,c,d] = std::array::from_fn(|_| Uuid::new_v4());
        let first = gate.enter(a);
        let _others = [b,c,d].map(|id| gate.enter(id));
        assert!(!gate.held(a) && gate.held(b));
        for _ in 0..6 { gate.sample(Healthy); }
        assert!(!gate.held(d));
        gate.sample(High);
        assert!(!gate.held(b) && gate.held(c) && gate.held(d));
        drop(first);
        assert!(gate.held(c));
        gate.sample(Critical);
        assert!(gate.held(b));
        for _ in 0..9 { gate.sample(Healthy); }
        gate.sample(Marginal);
        for _ in 0..9 { gate.sample(Healthy); }
        assert!(gate.held(b));
        gate.sample(Healthy);
        assert!(!gate.held(b) && gate.held(c));
        for _ in 0..5 { gate.sample(Healthy); }
        assert!(!gate.held(c) && gate.held(d) && gate.throttled());
        for _ in 0..10 { gate.sample(Healthy); }
        assert!(!gate.held(d) && !gate.throttled());
    }
}
