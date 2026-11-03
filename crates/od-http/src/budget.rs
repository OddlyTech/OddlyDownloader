//! Cancellation-safe limits shared by every transfer in an engine instance.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use od_core::hosts::{HOST_COOLDOWN_MS, HostProfile, MAX_HOST_PROFILES, host_key};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use url::Url;

#[derive(Debug)]
pub struct ConnectionBudget {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    global: usize,
    per_host: usize,
    state: Mutex<State>,
    changed: Notify,
}

#[derive(Debug, Default)]
struct State {
    active: usize,
    hosts: HashMap<String, HostState>,
}

#[derive(Debug, Default)]
struct HostState {
    active: usize,
    profile: Option<HostProfile>,
    dirty: bool,
}

pub struct ConnectionPermit {
    inner: Arc<Inner>,
    host: String,
    slots: usize,
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        let mut state = self.inner.state.lock().expect("connection budget lock");
        state.active -= self.slots;
        state.hosts.get_mut(&self.host).expect("leased host").active -= self.slots;
        drop(state);
        self.inner.changed.notify_waiters();
    }
}

#[derive(Debug, thiserror::Error)]
#[error("waiting for a connection slot was cancelled")]
pub struct Cancelled;

impl Default for ConnectionBudget {
    fn default() -> Self {
        Self::new(128, 32)
    }
}

impl ConnectionBudget {
    pub fn new(global: usize, per_host: usize) -> Self {
        Self {
            inner: Arc::new(Inner {
                global: global.clamp(1, 128),
                per_host: per_host.clamp(1, 32),
                state: Mutex::new(State::default()),
                changed: Notify::new(),
            }),
        }
    }

    pub fn restore_profiles(&self, profiles: Vec<HostProfile>) {
        let now = unix_millis();
        let mut state = self.inner.state.lock().expect("connection budget lock");
        for mut profile in profiles.into_iter().take(MAX_HOST_PROFILES) {
            if profile.validate().is_err() {
                continue;
            }
            if let Some((_, until)) = profile.active_cap(now) {
                profile.cap_until = Some(until.min(now.saturating_add(HOST_COOLDOWN_MS)));
            } else {
                profile.cap_connections = None;
                profile.cap_until = None;
            }
            let host = state.hosts.entry(profile.host.clone()).or_default();
            if host
                .profile
                .as_ref()
                .is_none_or(|current| current.updated_at < profile.updated_at)
            {
                host.profile = Some(profile);
            }
        }
    }

    pub fn profile(&self, host: &str) -> Option<HostProfile> {
        self.inner
            .state
            .lock()
            .expect("connection budget lock")
            .hosts
            .get(host)
            .and_then(|state| state.profile.clone())
    }

    pub fn take_updated_profiles(&self) -> Vec<HostProfile> {
        let mut state = self.inner.state.lock().expect("connection budget lock");
        let mut profiles = Vec::new();
        for host in state.hosts.values_mut() {
            if host.dirty && profiles.len() < MAX_HOST_PROFILES {
                if let Some(profile) = &host.profile {
                    profiles.push(profile.clone());
                }
                host.dirty = false;
            }
        }
        prune(&mut state);
        profiles
    }

    pub(crate) fn observe(&self, host: &str, best: Option<usize>, ranges: Option<bool>) {
        let mut state = self.inner.state.lock().expect("connection budget lock");
        let entry = state.hosts.entry(host.to_owned()).or_default();
        let profile = entry
            .profile
            .get_or_insert_with(|| HostProfile::new(host.to_owned()));
        let mut changed = false;
        if let Some(best) = best {
            changed |= profile.best_connections != best;
            profile.best_connections = best.clamp(1, 32);
        }
        if let Some(ranges) = ranges {
            changed |= profile.ranges_supported != Some(ranges);
            profile.ranges_supported = Some(ranges);
        }
        if changed {
            profile.updated_at = unix_millis();
            entry.dirty = true;
        }
    }

    pub(crate) fn congested(&self, host: &str, cap: usize) {
        let now = unix_millis();
        let mut state = self.inner.state.lock().expect("connection budget lock");
        let entry = state.hosts.entry(host.to_owned()).or_default();
        let profile = entry
            .profile
            .get_or_insert_with(|| HostProfile::new(host.to_owned()));
        let cap = cap.clamp(1, 32);
        profile.cap_connections = Some(
            profile
                .active_cap(now)
                .map_or(cap, |(previous, _)| previous.min(cap)),
        );
        profile.cap_until = Some(now.saturating_add(HOST_COOLDOWN_MS));
        profile.updated_at = now;
        entry.dirty = true;
        drop(state);
        self.inner.changed.notify_waiters();
    }

    pub(crate) async fn changed(&self) {
        self.inner.changed.notified().await;
    }

    /// Hostnames, not URL paths or query strings, key the shared quota.
    pub async fn acquire(
        &self,
        url: &Url,
        cancel: &CancellationToken,
    ) -> Result<ConnectionPermit, Cancelled> {
        self.acquire_slots(url, 1, cancel).await
    }

    /// Reserve an FTP control/data pair atomically, without holding half a lease.
    pub(crate) async fn acquire_slots(
        &self,
        url: &Url,
        slots: usize,
        cancel: &CancellationToken,
    ) -> Result<ConnectionPermit, Cancelled> {
        if slots == 0 || slots > self.inner.global || slots > self.inner.per_host {
            return Err(Cancelled);
        }
        let key = host_key(url).ok_or(Cancelled)?;
        loop {
            let changed = self.inner.changed.notified();
            tokio::pin!(changed);
            // Register before inspecting state to avoid losing a release or cap change.
            changed.as_mut().enable();
            if cancel.is_cancelled() {
                return Err(Cancelled);
            }
            let expires = {
                let mut state = self.inner.state.lock().expect("connection budget lock");
                prune(&mut state);
                let global_available = state.active + slots <= self.inner.global;
                let host = state.hosts.entry(key.clone()).or_default();
                let now = unix_millis();
                let cap = host
                    .profile
                    .as_ref()
                    .and_then(|profile| profile.active_cap(now));
                let limit =
                    cap.map_or(self.inner.per_host, |(cap, _)| cap.min(self.inner.per_host));
                if global_available && host.active + slots <= limit {
                    host.active += slots;
                    state.active += slots;
                    return Ok(ConnectionPermit {
                        inner: self.inner.clone(),
                        host: key,
                        slots,
                    });
                }
                cap.map(|(_, until)| Duration::from_millis(until.saturating_sub(now) as u64))
            };
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(Cancelled),
                () = &mut changed => {},
                () = tokio::time::sleep(expires.unwrap_or(Duration::from_secs(600))), if expires.is_some() => {},
            }
        }
    }
}

fn prune(state: &mut State) {
    if state.hosts.len() <= MAX_HOST_PROFILES * 2 {
        return;
    }
    let now = unix_millis();
    let mut idle: Vec<_> = state
        .hosts
        .iter()
        .filter(|(_, host)| {
            host.active == 0
                && !host.dirty
                && host
                    .profile
                    .as_ref()
                    .is_none_or(|profile| profile.active_cap(now).is_none())
        })
        .map(|(key, host)| {
            (
                host.profile
                    .as_ref()
                    .map_or(0, |profile| profile.updated_at),
                key.clone(),
            )
        })
        .collect();
    idle.sort_unstable();
    for (_, key) in idle
        .into_iter()
        .take(state.hosts.len().saturating_sub(MAX_HOST_PROFILES))
    {
        state.hosts.remove(&key);
    }
}

pub(crate) fn unix_millis() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn ftp_pairs_reserve_two_slots_atomically_and_cancel_without_a_partial_lease() {
        let budget = ConnectionBudget::new(2, 2);
        let url = Url::parse("ftp://example.test/file").unwrap();
        let cancel = CancellationToken::new();
        let http = budget.acquire(&url, &cancel).await.unwrap();
        let waiting = budget.acquire_slots(&url, 2, &cancel);
        tokio::pin!(waiting);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut waiting)
                .await
                .is_err()
        );
        assert_eq!(budget.inner.state.lock().unwrap().active, 1);
        cancel.cancel();
        assert!(waiting.await.is_err());
        assert_eq!(budget.inner.state.lock().unwrap().active, 1);
        drop(http);
        let cancel = CancellationToken::new();
        let pair = budget.acquire_slots(&url, 2, &cancel).await.unwrap();
        assert_eq!(budget.inner.state.lock().unwrap().active, 2);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), budget.acquire(&url, &cancel))
                .await
                .is_err()
        );
        drop(pair);
        assert_eq!(budget.inner.state.lock().unwrap().active, 0);
        assert!(budget.acquire_slots(&url, 3, &cancel).await.is_err());
    }

    #[tokio::test]
    async fn a_shared_cooldown_blocks_new_leases_until_active_count_falls() {
        let budget = ConnectionBudget::new(8, 8);
        let url = Url::parse("http://example.test/file").unwrap();
        let cancel = CancellationToken::new();
        let first = budget.acquire(&url, &cancel).await.unwrap();
        let second = budget.acquire(&url, &cancel).await.unwrap();
        budget.congested("example.test", 1);
        drop(first);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), budget.acquire(&url, &cancel))
                .await
                .is_err()
        );
        drop(second);
        let _permit = tokio::time::timeout(Duration::from_secs(1), budget.acquire(&url, &cancel))
            .await
            .unwrap()
            .unwrap();
        let profile = budget.take_updated_profiles().pop().unwrap();
        assert_eq!(profile.cap_connections, Some(1));
        assert!(budget.take_updated_profiles().is_empty());
    }

    #[tokio::test]
    async fn restored_caps_expire_and_a_waiter_wakes_without_another_release() {
        let budget = ConnectionBudget::new(4, 4);
        let url = Url::parse("http://example.test/").unwrap();
        let mut profile = HostProfile::new("example.test".into());
        profile.best_connections = 4;
        profile.cap_connections = Some(1);
        profile.cap_until = Some(unix_millis() + 250);
        profile.updated_at = unix_millis();
        budget.restore_profiles(vec![profile]);
        let cancel = CancellationToken::new();
        let _first = budget.acquire(&url, &cancel).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), budget.acquire(&url, &cancel))
                .await
                .is_err()
        );
        let _second = tokio::time::timeout(Duration::from_secs(2), budget.acquire(&url, &cancel))
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn host_limits_share_across_ports_and_global_limits_across_hosts() {
        let budget = ConnectionBudget::new(2, 1);
        let cancel = CancellationToken::new();
        let first = Url::parse("https://example.test:443/first").unwrap();
        let same_host = Url::parse("http://example.test:8080/second").unwrap();
        let other = Url::parse("https://other.test/").unwrap();
        let third = Url::parse("https://third.test/").unwrap();
        let first_permit = budget.acquire(&first, &cancel).await.unwrap();
        assert!(
            tokio::time::timeout(
                Duration::from_millis(20),
                budget.acquire(&same_host, &cancel)
            )
            .await
            .is_err()
        );
        let other_permit = budget.acquire(&other, &cancel).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), budget.acquire(&third, &cancel))
                .await
                .is_err()
        );
        drop(first_permit);
        let _third_permit = budget.acquire(&third, &cancel).await.unwrap();
        drop(other_permit);
        let _same_host_permit = budget.acquire(&same_host, &cancel).await.unwrap();
    }

    #[tokio::test]
    async fn cancellation_does_not_leak_a_host_or_global_slot() {
        let budget = ConnectionBudget::new(1, 1);
        let active = CancellationToken::new();
        let waiting = CancellationToken::new();
        let first = Url::parse("https://first.test/").unwrap();
        let second = Url::parse("https://second.test/").unwrap();
        let permit = budget.acquire(&first, &active).await.unwrap();
        let acquire = budget.acquire(&second, &waiting);
        tokio::pin!(acquire);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut acquire)
                .await
                .is_err()
        );
        waiting.cancel();
        assert!(acquire.await.is_err());
        drop(permit);
        let _permit =
            tokio::time::timeout(Duration::from_secs(1), budget.acquire(&second, &active))
                .await
                .unwrap()
                .unwrap();
    }
}
