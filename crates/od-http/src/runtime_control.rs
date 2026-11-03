//! Adaptation state shared by the transfer supervisor and its workers.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use od_core::hosts::{HOST_COOLDOWN_MS, host_key};
use tokio::sync::Notify;
use url::Url;

use crate::adaptive::{AdaptiveSettings, ConnectionController};
use crate::budget::{ConnectionBudget, unix_millis};
use crate::download::Progress;
use crate::error::TransferError;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionFeedback {
    pub best_connections: Option<usize>,
    pub cap_connections: Option<usize>,
    pub cap_until_unix_ms: Option<i64>,
    pub ranges_supported: Option<bool>,
}

struct State {
    controller: ConnectionController,
    feedback: ConnectionFeedback,
    fixed: bool,
    parallel: bool,
    host: Option<String>,
    mixed_hosts: bool,
    settings: AdaptiveSettings,
}

pub(crate) struct RuntimeControl {
    started: Instant,
    state: Mutex<State>,
    changed: Notify,
    budget: Arc<ConnectionBudget>,
    progress: Arc<Progress>,
}

pub(crate) struct ConnectionActivity(Arc<Progress>);

impl Drop for ConnectionActivity {
    fn drop(&mut self) {
        self.0.active_connections.fetch_sub(1, Ordering::Relaxed);
    }
}

impl RuntimeControl {
    pub fn new(
        settings: AdaptiveSettings,
        budget: Arc<ConnectionBudget>,
        progress: Arc<Progress>,
    ) -> Self {
        let fixed = settings.fixed;
        Self {
            started: Instant::now(),
            state: Mutex::new(State {
                controller: ConnectionController::new(settings.clone()),
                feedback: ConnectionFeedback::default(),
                fixed,
                parallel: true,
                host: None,
                mixed_hosts: false,
                settings,
            }),
            changed: Notify::new(),
            budget,
            progress,
        }
    }

    pub fn connection_started(&self) -> ConnectionActivity {
        self.progress
            .active_connections
            .fetch_add(1, Ordering::Relaxed);
        ConnectionActivity(self.progress.clone())
    }

    pub fn target(&self) -> usize {
        let state = self.state.lock().expect("adaptation lock");
        if !state.parallel {
            return 1;
        }
        let target = state.controller.target();
        if state.fixed {
            return target;
        }
        self.active_cap(&state)
            .map_or(target, |(cap, _)| target.min(cap))
    }

    fn active_cap(&self, state: &State) -> Option<(usize, i64)> {
        state
            .host
            .as_ref()
            .and_then(|host| self.budget.profile(host))
            .and_then(|profile| profile.active_cap(unix_millis()))
    }

    pub fn response_host(&self, url: &Url) {
        let Some(host) = host_key(url) else {
            return;
        };
        let mut state = self.state.lock().expect("adaptation lock");
        if let Some(current) = &state.host {
            state.mixed_hosts |= current != &host;
            return;
        }
        state.host = Some(host.clone());
        if !state.fixed
            && let Some(profile) = self.budget.profile(&host)
        {
            let mut settings = state.settings.clone();
            settings.initial_connections = profile
                .initial_connections(unix_millis())
                .min(settings.max_connections);
            state.controller = ConnectionController::new(settings);
            if let Some((cap, until)) = profile.active_cap(unix_millis()) {
                state
                    .controller
                    .impose_cap(self.started.elapsed(), cap, remaining_cooldown(until));
            }
        }
    }

    pub fn feedback(&self) -> ConnectionFeedback {
        self.state.lock().expect("adaptation lock").feedback
    }

    pub fn ranges(&self, supported: bool, validated: bool) {
        let mut state = self.state.lock().expect("adaptation lock");
        state.feedback.ranges_supported = Some(supported);
        state.parallel = supported && validated;
        if !supported && !state.fixed {
            state.feedback.best_connections = Some(1);
        }
        if let Some(host) = &state.host {
            self.budget
                .observe(host, state.feedback.best_connections, Some(supported));
        }
    }

    pub fn observe(&self, bytes_per_second: u64) {
        let mut state = self.state.lock().expect("adaptation lock");
        if let Some((cap, until)) = self.active_cap(&state) {
            state
                .controller
                .impose_cap(self.started.elapsed(), cap, remaining_cooldown(until));
        }
        // A waiting worker is not a measured connection. Tail shrinkage and
        // shared quota contention must not produce misleading host profiles.
        if self.progress.active_connections.load(Ordering::Relaxed) < state.controller.target() {
            return;
        }
        state
            .controller
            .observe(self.started.elapsed(), bytes_per_second);
        state.feedback.best_connections = state.controller.best_connections();
        if !state.fixed
            && !state.mixed_hosts
            && let Some(host) = &state.host
        {
            self.budget.observe(
                host,
                state.feedback.best_connections,
                state.feedback.ranges_supported,
            );
        }
        if state
            .feedback
            .cap_until_unix_ms
            .is_some_and(|until| until <= unix_millis())
        {
            state.feedback.cap_connections = None;
            state.feedback.cap_until_unix_ms = None;
        }
    }

    pub fn failure(&self, host: &str, error: &TransferError) {
        if !matches!(
            error,
            TransferError::Status(429 | 503)
                | TransferError::ConnectionRefused
                | TransferError::ConnectionReset
        ) {
            return;
        }
        let mut state = self.state.lock().expect("adaptation lock");
        if state.fixed {
            return;
        }
        if let Some((cap, until)) = self
            .budget
            .profile(host)
            .and_then(|profile| profile.active_cap(unix_millis()))
        {
            state
                .controller
                .impose_cap(self.started.elapsed(), cap, remaining_cooldown(until));
        }
        let target = state.controller.congestion(self.started.elapsed());
        state.feedback.best_connections = None;
        state.feedback.cap_connections = Some(target);
        state.feedback.cap_until_unix_ms = Some(unix_millis().saturating_add(HOST_COOLDOWN_MS));
        self.budget.congested(host, target);
        drop(state);
        self.changed.notify_one();
    }

    pub async fn changed(&self) {
        tokio::select! {
            () = self.changed.notified() => {},
            () = self.budget.changed() => {},
        }
    }
}

fn remaining_cooldown(until: i64) -> Duration {
    Duration::from_millis(
        until
            .saturating_sub(unix_millis())
            .clamp(0, HOST_COOLDOWN_MS) as u64,
    )
}
