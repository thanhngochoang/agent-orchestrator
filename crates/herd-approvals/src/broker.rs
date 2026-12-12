//! Broker that settles asks through the shared SQLite store: either the
//! policy approves on the spot, or a `pending` request waits for the user.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use herd_core::ids::RunId;
use herd_core::request::{Ask, Broker, Decision, EXPIRED_MESSAGE, RequestState};
use herd_store::Store;

use crate::policy::Policy;

/// How often the DB is polled for a decision.
pub const POLL: Duration = Duration::from_millis(500);

pub struct StoreBroker {
    store: Store,
    run: RunId,
    policy: Policy,
    timeout: Duration,
    note: Arc<dyn Fn(&str) + Send + Sync>,
    poll: Duration,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn internal(e: impl std::fmt::Display) -> Decision {
    Decision::Deny {
        message: format!("herd internal error: {e}"),
    }
}

impl StoreBroker {
    pub fn new(
        store: Store,
        run: RunId,
        policy: Policy,
        timeout: Duration,
        note: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> Self {
        StoreBroker {
            store,
            run,
            policy,
            timeout,
            note,
            poll: POLL,
        }
    }

    /// Overrides the poll interval (tests).
    pub fn with_poll(mut self, poll: Duration) -> Self {
        self.poll = poll;
        self
    }

    async fn wait_for_user(
        &self,
        ask: &Ask,
        cancel: impl Future<Output = ()>,
    ) -> Result<Decision, herd_store::StoreError> {
        let id = self.store.create_request(&self.run, ask, now_ms()).await?;
        // `cancel` is only raced once the request exists, so a cancelled ask
        // never leaves a pending request behind.
        let waited = tokio::select! {
            biased;
            () = cancel => {
                // If the user won the race this is a no-op.
                self.store
                    .decide_request(id, RequestState::Expired, None, now_ms())
                    .await?;
                return Ok(Decision::Deny {
                    message: EXPIRED_MESSAGE.into(),
                });
            }
            r = self.wait_for_request(id, ask) => r,
        };
        match waited {
            Ok(d) => Ok(d),
            Err(e) => {
                // Do not leave an orphaned pending request behind.
                let _ = self
                    .store
                    .decide_request(id, RequestState::Expired, None, now_ms())
                    .await;
                Err(e)
            }
        }
    }

    async fn wait_for_request(
        &self,
        id: i64,
        ask: &Ask,
    ) -> Result<Decision, herd_store::StoreError> {
        self.store.sync_waiting(&self.run).await?;
        (self.note)(&format!(
            "request #{id} {}: {}",
            ask.kind.as_str(),
            ask.summary
        ));
        let timeout_ms = i64::try_from(self.timeout.as_millis()).unwrap_or(i64::MAX);
        loop {
            let Some(rec) = self.store.get_request(id).await? else {
                return Ok(internal(format!("request #{id} disappeared")));
            };
            match rec.state {
                RequestState::Approved => return Ok(Decision::Allow),
                RequestState::Denied => {
                    return Ok(Decision::Deny {
                        message: rec.answer.unwrap_or_else(|| "denied by the user".into()),
                    });
                }
                RequestState::Answered => {
                    return Ok(Decision::Answer {
                        text: rec.answer.unwrap_or_default(),
                    });
                }
                RequestState::Expired => {
                    return Ok(Decision::Deny {
                        message: EXPIRED_MESSAGE.into(),
                    });
                }
                RequestState::Pending => {}
            }
            let now = now_ms();
            if now.saturating_sub(rec.created_ms) >= timeout_ms {
                // If the user won the race this is a no-op; the next loop
                // iteration reads the real outcome.
                self.store
                    .decide_request(id, RequestState::Expired, None, now)
                    .await?;
                continue;
            }
            tokio::time::sleep(self.poll).await;
        }
    }
}

impl StoreBroker {
    /// [`Broker::decide`], but when `cancel` resolves before a decision the
    /// request is decided `Expired` (and the run's waiting state re-synced),
    /// and the decision is a deny with [`EXPIRED_MESSAGE`].
    pub async fn decide_or_cancel(&self, ask: Ask, cancel: impl Future<Output = ()>) -> Decision {
        if let Some(d) = self.auto(&ask) {
            return d;
        }
        let decision = match self.wait_for_user(&ask, cancel).await {
            Ok(d) => d,
            Err(e) => internal(e),
        };
        // Best effort: bring Waiting back to Running; a failure here must
        // not turn the user's decision into something else.
        if let Err(e) = self.store.sync_waiting(&self.run).await
            && matches!(decision, Decision::Allow | Decision::Answer { .. })
        {
            return internal(e);
        }
        decision
    }
}

impl Broker for StoreBroker {
    async fn decide(&self, ask: Ask) -> Decision {
        self.decide_or_cancel(ask, std::future::pending()).await
    }

    /// The one policy check, shared with [`Broker::decide`]: `Some(Allow)`
    /// (and an `auto-approved` note) exactly when the policy approves `ask`.
    fn auto(&self, ask: &Ask) -> Option<Decision> {
        if !self.policy.auto_allows(ask) {
            return None;
        }
        (self.note)(&format!(
            "auto-approved {}: {}",
            ask.kind.as_str(),
            ask.summary
        ));
        Some(Decision::Allow)
    }

    fn note(&self, text: &str) {
        (self.note)(text);
    }

    /// Fail-open: a write error is noted, never fatal.
    async fn record_session(&self, id: &str) {
        if let Err(e) = self.store.set_session_id(&self.run, id).await {
            (self.note)(&format!("could not record session id: {e}"));
        }
    }
}
