//! A sampled command is evidence, never launch authority. The store advances
//! this clock under the same write transaction as the durable stop request.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WatchSample {
    pub runtime: Uuid,
    pub run: Uuid,
    pub sequence: u64,
    pub phase: WatchPhase,
    /// Cumulative native evidence for this command, not just the last heartbeat.
    pub tool_seen: bool,
    pub actions: Vec<WatchAction>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchPhase { Progress, Model, Tool, Paused, Wait, Stranded }

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchAction { Started, ModelStarted, ModelFinished, ToolStarted, ToolFinished }

impl WatchAction {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Started => "started", Self::ModelStarted => "model_started",
            Self::ModelFinished => "model_finished", Self::ToolStarted => "tool_started",
            Self::ToolFinished => "tool_finished",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WatchDecision { Observe, Stop }

pub(crate) const GRACE_MS: u64 = 15 * 60_000;
pub(crate) const CONFIRM_MS: u64 = 5 * 60_000;
const MAX_ACTIONS: usize = 8;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StopState { Requested, Unconfirmed, Confirmed }

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct WatchClock {
    /// Frozen at the requesting sample once the action budget is consumed.
    pub sample: WatchSample,
    pub generation: u64,
    pub first_ms: u64,
    pub last_ms: u64,
    pub progress_ms: u64,
    pub since_ms: Option<u64>,
    pub confirm_ms: Option<u64>,
    pub effects_possible: bool,
    #[serde(default)]
    pub requested_ms: Option<u64>,
    pub stop: Option<StopState>,
    /// Set by a durable policy transition after a stop was requested.
    #[serde(default)]
    pub inhibited: bool,
}

impl WatchSample {
    fn bounded(&self) -> Self {
        Self { actions: self.actions[self.actions.len().saturating_sub(MAX_ACTIONS)..].to_vec(),
            ..*self }
    }

    fn effects_possible(&self) -> bool {
        self.tool_seen || self.phase == WatchPhase::Tool || self.actions.iter()
            .any(|action| matches!(action, WatchAction::ToolStarted | WatchAction::ToolFinished))
    }
}

impl WatchClock {
    pub(crate) fn new(sample: &WatchSample, generation: u64, now: u64, prior_turn: bool) -> Self {
        Self { sample: sample.bounded(), generation, first_ms: now, last_ms: now,
            progress_ms: now, since_ms: None, confirm_ms: None,
            effects_possible: prior_turn || sample.effects_possible(), requested_ms: None, stop: None, inhibited: false }
    }

    pub(crate) fn matches_request(&self, sample: &WatchSample) -> bool {
        self.stop.is_some() && self.sample.run == sample.run && self.sample.runtime == sample.runtime
            && self.sample.sequence == sample.sequence && sample.phase == WatchPhase::Stranded
            && self.sample.tool_seen == sample.tool_seen
            && self.sample.actions.as_slice() == &sample.actions[sample.actions.len().saturating_sub(MAX_ACTIONS)..]
    }

    pub(crate) fn elapsed_ms(&self) -> u64 { self.last_ms.saturating_sub(self.first_ms) }

    pub(crate) fn observe(&mut self, sample: &WatchSample, generation: u64, allowed: bool,
        budget_spent: bool, now: u64) -> WatchDecision {
        self.effects_possible |= sample.effects_possible();
        if self.stop.is_some() {
            // No second request, even across restart or a lost response. New
            // activity also excludes a replay based on the old idle witness.
            self.effects_possible |= sample.sequence != self.sample.sequence || sample.phase != WatchPhase::Stranded;
            self.inhibited |= !allowed || self.generation != generation || sample.phase != WatchPhase::Stranded
                || sample.sequence != self.sample.sequence;
            // A crash can fall between the durable reservation and the native
            // response. Still seeing the live command is not acknowledgement.
            // Spend no additional action: hand off for readback on the next tick.
            let requested = *self.requested_ms.get_or_insert(self.last_ms);
            self.last_ms = self.last_ms.max(now);
            if self.stop == Some(StopState::Requested) && now.saturating_sub(requested) >= CONFIRM_MS {
                self.stop = Some(StopState::Unconfirmed);
            }
            return WatchDecision::Observe;
        }
        let bounded = sample.bounded();
        let changed = self.sample != bounded || self.generation != generation;
        let stale = now < self.last_ms || (self.sample.run == sample.run && sample.sequence < self.sample.sequence);
        self.last_ms = self.last_ms.max(now);
        if changed || stale || !allowed || sample.phase != WatchPhase::Stranded {
            self.since_ms = None;
            self.confirm_ms = None;
        }
        if stale { return WatchDecision::Observe; }
        if changed { self.progress_ms = now; }
        self.sample = bounded;
        self.generation = generation;
        if !allowed || sample.phase != WatchPhase::Stranded { return WatchDecision::Observe; }
        let since = *self.since_ms.get_or_insert(now);
        if now.saturating_sub(since) < GRACE_MS { return WatchDecision::Observe; }
        let confirmation = *self.confirm_ms.get_or_insert(now);
        if budget_spent || now.saturating_sub(confirmation) < CONFIRM_MS { return WatchDecision::Observe; }
        self.stop = Some(StopState::Requested);
        self.requested_ms = Some(now);
        WatchDecision::Stop
    }
}
