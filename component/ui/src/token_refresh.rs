//! Access-token refresh coordination in the UI process (0.8.0).
//!
//! * Manual (`refreshAccessToken` from RefreshAccessToken): always runs, after any refresh that
//!   is already in flight.
//! * Automatic: after an API operation fails with `api_unauthorized` (401 or empty 200), or the
//!   page reports a plugin-side 401, while a refresh token is set. Single-flight: concurrent
//!   failures wait for the one running refresh and then retry with its token. At most one
//!   automatic refresh per 60 s; if it fails, everything behaves as before 0.8.0.
//!
//! The credentials are kept here, outside the page-visible `ChatConfig`, and never logged.
//! Waiting for a running refresh is bounded (the operation deadline, or `MAX_REFRESH_WAIT`),
//! and the slot is released even if the refresh panics.
use crate::easybusy_api::{ApiFailure, OperationControl, RefreshCredentials};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

pub const AUTO_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
/// Upper bound for waiting on another refresh when the caller has no operation deadline.
pub const MAX_REFRESH_WAIT: Duration = Duration::from_secs(30);
/// How often a waiter re-checks cancellation of its operation.
const WAIT_SLICE: Duration = Duration::from_millis(100);

#[derive(Default)]
struct Inner {
    credentials: Option<RefreshCredentials>,
    in_flight: bool,
    last_auto: Option<Instant>,
}

#[derive(Default)]
pub struct TokenRefresher {
    inner: Mutex<Inner>,
    finished: Condvar,
}

/// What an automatic refresh attempt did.
#[derive(Debug, PartialEq, Eq)]
pub enum AutoRefresh {
    /// A new token was applied by this call: retry the failed operation once.
    Refreshed,
    /// Another refresh changed the token meanwhile: retry with it, no new refresh.
    TokenChanged,
    /// No refresh token, or the last automatic refresh was less than 60 s ago.
    NotAttempted,
    /// The refresh endpoint failed, or another refresh did not finish in time; the original
    /// failure stands.
    Failed,
}

/// Successful refresh: whether a new refresh token was issued (and stored).
#[derive(Debug, PartialEq, Eq)]
pub struct Refreshed {
    pub refresh_rotated: bool,
}

/// Failure of a refresh closure. `rotated_refresh_token` is set when the endpoint did issue a
/// new refresh token but a later step failed (e.g. applying the access token): the old refresh
/// token is already spent, so the new one is stored anyway. No Debug on purpose.
pub(crate) struct RefreshError {
    pub failure: ApiFailure,
    pub rotated_refresh_token: Option<String>,
}

impl From<ApiFailure> for RefreshError {
    fn from(failure: ApiFailure) -> Self {
        Self {
            failure,
            rotated_refresh_token: None,
        }
    }
}

/// Holds the single-flight slot. Dropping it (also while unwinding from a panic in the refresh)
/// stores a newly issued refresh token, frees the slot and wakes the waiters.
struct Claim<'a> {
    refresher: &'a TokenRefresher,
    used: RefreshCredentials,
    new_refresh_token: Option<String>,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        let mut inner = self.refresher.lock();
        // A SetRefreshToken from 1C during the refresh wins over the rotated token.
        if let (Some(token), Some(current)) =
            (self.new_refresh_token.take(), inner.credentials.as_mut())
        {
            if *current == self.used {
                current.refresh_token = token;
            }
        }
        inner.in_flight = false;
        drop(inner);
        self.refresher.finished.notify_all();
    }
}

/// Why `claim` did not hand out the slot.
enum Unclaimed {
    Outcome(AutoRefresh),
    /// The running refresh did not finish before the deadline, or the operation was cancelled.
    Wait(ApiFailure),
}

fn wait_timeout_failure() -> ApiFailure {
    ApiFailure {
        code: "api_timeout",
        message: "Another access token refresh is still running".to_string(),
        partial_result: None,
    }
}

fn not_set_failure() -> ApiFailure {
    ApiFailure {
        code: "refresh_token_not_set",
        message: "Call SetRefreshToken before RefreshAccessToken".to_string(),
        partial_result: None,
    }
}

impl TokenRefresher {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `None` clears the credentials (SetRefreshToken with an empty token, or a new Init).
    pub(crate) fn set_credentials(&self, credentials: Option<RefreshCredentials>) {
        self.lock().credentials = credentials.filter(RefreshCredentials::is_valid);
    }

    pub(crate) fn has_credentials(&self) -> bool {
        self.lock().credentials.is_some()
    }

    /// Waits (until `deadline`, or until `control` is cancelled or expires) for a running
    /// refresh and claims the slot.
    fn claim(
        &self,
        deadline: Instant,
        control: Option<&OperationControl>,
        auto: Option<(Instant, &dyn Fn() -> bool)>,
    ) -> Result<Claim<'_>, Unclaimed> {
        let mut inner = self.lock();
        while inner.in_flight {
            if let Some(control) = control {
                control.checkpoint().map_err(Unclaimed::Wait)?;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Unclaimed::Wait(wait_timeout_failure()));
            }
            let slice = if control.is_some() {
                left.min(WAIT_SLICE)
            } else {
                left
            };
            inner = self
                .finished
                .wait_timeout(inner, slice)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        if let Some((now, token_changed)) = auto {
            if token_changed() {
                return Err(Unclaimed::Outcome(AutoRefresh::TokenChanged));
            }
            if inner
                .last_auto
                .is_some_and(|last| now.saturating_duration_since(last) < AUTO_REFRESH_INTERVAL)
            {
                return Err(Unclaimed::Outcome(AutoRefresh::NotAttempted));
            }
        }
        let Some(credentials) = inner.credentials.clone() else {
            return Err(Unclaimed::Outcome(AutoRefresh::NotAttempted));
        };
        if let Some((now, _)) = auto {
            inner.last_auto = Some(now);
        }
        inner.in_flight = true;
        Ok(Claim {
            refresher: self,
            used: credentials,
            new_refresh_token: None,
        })
    }

    /// Runs `refresh` in the claimed slot. The slot is released when this returns or unwinds.
    fn run<F, E>(&self, mut claim: Claim<'_>, refresh: F) -> Result<Refreshed, ApiFailure>
    where
        F: FnOnce(&RefreshCredentials) -> Result<Option<String>, E>,
        E: Into<RefreshError>,
    {
        match refresh(&claim.used) {
            Ok(new_refresh_token) => {
                let refresh_rotated = new_refresh_token.is_some();
                claim.new_refresh_token = new_refresh_token;
                Ok(Refreshed { refresh_rotated })
            }
            Err(error) => {
                let error = error.into();
                claim.new_refresh_token = error.rotated_refresh_token;
                Err(error.failure)
            }
        }
    }

    /// `refresh` calls the endpoint and applies the new access token (before the slot is
    /// released, so waiters see it) and returns the new refresh token, if any. Waits at most
    /// `MAX_REFRESH_WAIT` for a refresh that is already running.
    #[cfg(test)]
    pub(crate) fn refresh_manual<F, E>(&self, refresh: F) -> Result<Refreshed, ApiFailure>
    where
        F: FnOnce(&RefreshCredentials) -> Result<Option<String>, E>,
        E: Into<RefreshError>,
    {
        self.refresh_manual_until(Instant::now() + MAX_REFRESH_WAIT, None, refresh)
    }

    /// Like `refresh_manual`, but waits for a running refresh only within the operation:
    /// `api_cancelled` / `api_timeout` from `control` end the wait.
    pub(crate) fn refresh_manual_with_control<F, E>(
        &self,
        control: &OperationControl,
        refresh: F,
    ) -> Result<Refreshed, ApiFailure>
    where
        F: FnOnce(&RefreshCredentials) -> Result<Option<String>, E>,
        E: Into<RefreshError>,
    {
        self.refresh_manual_until(control.deadline(), Some(control), refresh)
    }

    fn refresh_manual_until<F, E>(
        &self,
        deadline: Instant,
        control: Option<&OperationControl>,
        refresh: F,
    ) -> Result<Refreshed, ApiFailure>
    where
        F: FnOnce(&RefreshCredentials) -> Result<Option<String>, E>,
        E: Into<RefreshError>,
    {
        let claim = self
            .claim(deadline, control, None)
            .map_err(|unclaimed| match unclaimed {
                Unclaimed::Wait(failure) => failure,
                Unclaimed::Outcome(_) => not_set_failure(),
            })?;
        self.run(claim, refresh)
    }

    /// `token_changed`: whether the access token differs from the one that was rejected.
    /// Waits at most `MAX_REFRESH_WAIT` for a refresh that is already running.
    pub(crate) fn refresh_auto<F, E>(
        &self,
        now: Instant,
        token_changed: &dyn Fn() -> bool,
        refresh: F,
    ) -> AutoRefresh
    where
        F: FnOnce(&RefreshCredentials) -> Result<Option<String>, E>,
        E: Into<RefreshError>,
    {
        let claim = match self.claim(
            Instant::now() + MAX_REFRESH_WAIT,
            None,
            Some((now, token_changed)),
        ) {
            Ok(claim) => claim,
            Err(Unclaimed::Outcome(outcome)) => return outcome,
            Err(Unclaimed::Wait(_)) => return AutoRefresh::Failed,
        };
        match self.run(claim, refresh) {
            Ok(_) => AutoRefresh::Refreshed,
            Err(_) => AutoRefresh::Failed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};

    fn credentials(token: &str) -> RefreshCredentials {
        serde_json::from_value(serde_json::json!({"integrationClient":"onec","refreshToken":token}))
            .unwrap()
    }

    fn failure() -> ApiFailure {
        ApiFailure {
            code: "token_refresh_failed",
            message: "x".into(),
            partial_result: None,
        }
    }

    #[test]
    fn manual_refresh_requires_credentials_and_stores_a_rotated_refresh_token() {
        let refresher = TokenRefresher::default();
        assert_eq!(
            refresher
                .refresh_manual(|_| Ok::<_, ApiFailure>(None))
                .unwrap_err()
                .code,
            "refresh_token_not_set"
        );
        refresher.set_credentials(Some(credentials("r1")));
        assert!(refresher.has_credentials());
        let used = StdMutex::new(String::new());
        let done = refresher
            .refresh_manual(|credentials| {
                *used.lock().unwrap() = credentials.refresh_token.clone();
                Ok::<_, ApiFailure>(Some("r2".into()))
            })
            .unwrap();
        assert!(done.refresh_rotated);
        assert_eq!(*used.lock().unwrap(), "r1");
        refresher
            .refresh_manual(|credentials| {
                assert_eq!(credentials.refresh_token, "r2");
                Ok::<_, ApiFailure>(None)
            })
            .unwrap();
        assert_eq!(
            refresher
                .refresh_manual(|_| Err(failure()))
                .unwrap_err()
                .code,
            "token_refresh_failed"
        );
        refresher.set_credentials(None);
        assert!(!refresher.has_credentials());
        refresher.set_credentials(Some(credentials("has space")));
        assert!(
            !refresher.has_credentials(),
            "invalid credentials are ignored"
        );
    }

    #[test]
    fn auto_refresh_is_throttled_to_once_per_minute() {
        let refresher = TokenRefresher::default();
        let unchanged = || false;
        let start = Instant::now();
        assert_eq!(
            refresher.refresh_auto(start, &unchanged, |_| Ok::<_, ApiFailure>(None)),
            AutoRefresh::NotAttempted
        );
        refresher.set_credentials(Some(credentials("r1")));
        assert_eq!(
            refresher.refresh_auto(start, &unchanged, |_| Err(failure())),
            AutoRefresh::Failed
        );
        let calls = AtomicUsize::new(0);
        let count = |_: &RefreshCredentials| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok::<_, ApiFailure>(None)
        };
        assert_eq!(
            refresher.refresh_auto(start + Duration::from_secs(59), &unchanged, count),
            AutoRefresh::NotAttempted
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            refresher.refresh_auto(start + Duration::from_secs(60), &unchanged, |_| Ok::<
                _,
                ApiFailure,
            >(
                None
            )),
            AutoRefresh::Refreshed
        );
        // Manual refreshes are never throttled.
        assert!(refresher
            .refresh_manual(|_| Ok::<_, ApiFailure>(None))
            .is_ok());
        assert!(refresher
            .refresh_manual(|_| Ok::<_, ApiFailure>(None))
            .is_ok());
        // A token that already changed needs no refresh, only a retry.
        assert_eq!(
            refresher.refresh_auto(start + Duration::from_secs(61), &|| true, |_| Ok::<
                _,
                ApiFailure,
            >(
                None
            )),
            AutoRefresh::TokenChanged
        );
    }

    #[test]
    fn concurrent_failures_share_one_refresh_single_flight() {
        let refresher = Arc::new(TokenRefresher::default());
        refresher.set_credentials(Some(credentials("r1")));
        let token = Arc::new(StdMutex::new("old".to_string()));
        let calls = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let first = {
            let (refresher, token, calls) = (refresher.clone(), token.clone(), calls.clone());
            std::thread::spawn(move || {
                let changed = || *token.lock().unwrap() != "old";
                refresher.refresh_auto(Instant::now(), &changed, |_| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    *token.lock().unwrap() = "new".into();
                    Ok::<_, ApiFailure>(None)
                })
            })
        };
        started_rx.recv().unwrap();
        let waiters: Vec<_> = (0..3)
            .map(|_| {
                let (refresher, token, calls) = (refresher.clone(), token.clone(), calls.clone());
                std::thread::spawn(move || {
                    let changed = || *token.lock().unwrap() != "old";
                    refresher.refresh_auto(Instant::now(), &changed, |_| {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Ok::<_, ApiFailure>(None)
                    })
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(50));
        release_tx.send(()).unwrap();
        assert_eq!(first.join().unwrap(), AutoRefresh::Refreshed);
        for waiter in waiters {
            assert_eq!(waiter.join().unwrap(), AutoRefresh::TokenChanged);
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "exactly one refresh request"
        );
    }

    #[test]
    fn credentials_replaced_during_a_refresh_are_not_overwritten() {
        let refresher = TokenRefresher::default();
        refresher.set_credentials(Some(credentials("r1")));
        refresher
            .refresh_manual(|_| {
                refresher_set_inside(&refresher);
                Ok::<_, ApiFailure>(Some("rotated".into()))
            })
            .unwrap();
        refresher
            .refresh_manual(|credentials| {
                assert_eq!(credentials.refresh_token, "from-1c");
                Ok::<_, ApiFailure>(None)
            })
            .unwrap();
    }

    fn refresher_set_inside(refresher: &TokenRefresher) {
        refresher.set_credentials(Some(credentials("from-1c")));
    }

    #[test]
    fn a_panicking_refresh_releases_the_slot() {
        let refresher = TokenRefresher::default();
        refresher.set_credentials(Some(credentials("r1")));
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            refresher.refresh_manual(|_| -> Result<Option<String>, ApiFailure> {
                panic!("refresh closure failed")
            })
        }));
        assert!(panicked.is_err());
        // Without the guard this would wait for the slot forever.
        let done = refresher
            .refresh_manual(|credentials| {
                assert_eq!(credentials.refresh_token, "r1");
                Ok::<_, ApiFailure>(None)
            })
            .unwrap();
        assert!(!done.refresh_rotated);
    }

    /// Holds the slot from another thread until `release` is sent.
    fn hold_slot(
        refresher: &Arc<TokenRefresher>,
    ) -> (std::thread::JoinHandle<()>, std::sync::mpsc::Sender<()>) {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = {
            let refresher = refresher.clone();
            std::thread::spawn(move || {
                refresher
                    .refresh_manual(|_| {
                        started_tx.send(()).unwrap();
                        release_rx.recv().unwrap();
                        Ok::<_, ApiFailure>(None)
                    })
                    .unwrap();
            })
        };
        started_rx.recv().unwrap();
        (holder, release_tx)
    }

    #[test]
    fn waiting_for_a_running_refresh_is_bounded_by_the_operation() {
        let refresher = Arc::new(TokenRefresher::default());
        refresher.set_credentials(Some(credentials("r1")));
        let (holder, release) = hold_slot(&refresher);

        let control = OperationControl::new(Duration::from_millis(150));
        let started = Instant::now();
        let error = refresher
            .refresh_manual_with_control(&control, |_| Ok::<_, ApiFailure>(None))
            .unwrap_err();
        assert_eq!(error.code, "api_timeout");
        assert!(started.elapsed() < Duration::from_secs(5));

        let control = Arc::new(OperationControl::new(Duration::from_secs(25)));
        let canceller = {
            let control = control.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                control.cancel();
            })
        };
        let error = refresher
            .refresh_manual_with_control(&control, |_| Ok::<_, ApiFailure>(None))
            .unwrap_err();
        assert_eq!(error.code, "api_cancelled");
        canceller.join().unwrap();

        release.send(()).unwrap();
        holder.join().unwrap();
        let control = OperationControl::new(Duration::from_secs(25));
        assert!(refresher
            .refresh_manual_with_control(&control, |_| Ok::<_, ApiFailure>(None))
            .is_ok());
    }

    #[test]
    fn rotated_refresh_token_is_kept_when_applying_the_access_token_fails() {
        let refresher = TokenRefresher::default();
        refresher.set_credentials(Some(credentials("r1")));
        let error = refresher
            .refresh_manual(|_| {
                Err::<Option<String>, _>(RefreshError {
                    failure: ApiFailure {
                        code: "ui_not_connected",
                        message: "x".into(),
                        partial_result: None,
                    },
                    rotated_refresh_token: Some("r2".into()),
                })
            })
            .unwrap_err();
        assert_eq!(error.code, "ui_not_connected");
        // The old refresh token is spent; the next refresh must use the rotated one.
        refresher
            .refresh_manual(|credentials| {
                assert_eq!(credentials.refresh_token, "r2");
                Ok::<_, ApiFailure>(None)
            })
            .unwrap();
        // Automatic refreshes keep it too.
        assert_eq!(
            refresher.refresh_auto(Instant::now(), &|| false, |_| {
                Err::<Option<String>, _>(RefreshError {
                    failure: failure(),
                    rotated_refresh_token: Some("r3".into()),
                })
            }),
            AutoRefresh::Failed
        );
        refresher
            .refresh_manual(|credentials| {
                assert_eq!(credentials.refresh_token, "r3");
                Ok::<_, ApiFailure>(None)
            })
            .unwrap();
    }
}
