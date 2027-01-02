use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock, Weak},
};

use super::services::StateMachineServices;
use tokio_util::sync::CancellationToken;

struct ActiveRun {
    run_id: String,
    cancel_token: CancellationToken,
    /// Connection that streams the prompt run directly; `None` for background and delegations.
    requester: Option<u64>,
}

struct SessionRunState {
    agent_run: Option<ActiveRun>,
    live_active: bool,
}

#[derive(Debug)]
pub(crate) enum StartRunError {
    AgentRunExists { run_id: String },
    LiveVoiceInteractionExists,
    LiveVoiceInteractionMissing,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CancelAgentRunResult {
    Cancelled,
    Stale { active_run_id: String },
    Absent,
}

#[derive(Default)]
pub struct ActiveRunRegistry {
    transition: Mutex<()>,
    runs_by_session: Mutex<HashMap<String, SessionRunState>>,
    services: OnceLock<Weak<StateMachineServices>>,
}

impl ActiveRunRegistry {
    pub(super) fn set_services(&self, services: Weak<StateMachineServices>) {
        self.services
            .set(services)
            .unwrap_or_else(|_| panic!("active run services already set"));
    }

    pub(super) fn lock_transition(&self) -> std::sync::MutexGuard<'_, ()> {
        self.transition.lock().expect("active run lock poisoned")
    }

    #[cfg(test)]
    pub(crate) fn start_prompt_run(
        &self,
        session_id: &str,
        run_id: String,
        cancel_token: CancellationToken,
    ) -> Result<(), StartRunError> {
        self.start_prompt_run_then(session_id, run_id, cancel_token, None, || {})
    }

    /// Registers the prompt run and runs `announced` while the transition lock is still held, so
    /// no finishing run can slip an idle update between registration and the busy update.
    pub(crate) fn start_prompt_run_then(
        &self,
        session_id: &str,
        run_id: String,
        cancel_token: CancellationToken,
        requester: Option<u64>,
        announced: impl FnOnce(),
    ) -> Result<(), StartRunError> {
        let _transition = self.lock_transition();
        let mut runs = self
            .runs_by_session
            .lock()
            .expect("active run lock poisoned");
        if let Some(state) = runs.get(session_id) {
            if let Some(agent_run) = &state.agent_run {
                return Err(StartRunError::AgentRunExists {
                    run_id: agent_run.run_id.clone(),
                });
            }
            if state.live_active {
                return Err(StartRunError::LiveVoiceInteractionExists);
            }
        }
        runs.insert(
            session_id.to_string(),
            SessionRunState {
                agent_run: Some(ActiveRun {
                    run_id,
                    cancel_token,
                    requester,
                }),
                live_active: false,
            },
        );
        drop(runs);
        announced();
        Ok(())
    }

    pub(crate) fn start_background_run(
        &self,
        session_id: &str,
        run_id: String,
        cancel_token: CancellationToken,
    ) -> Result<(), StartRunError> {
        let _transition = self.lock_transition();
        let mut runs = self
            .runs_by_session
            .lock()
            .expect("active run lock poisoned");
        let state = runs
            .entry(session_id.to_string())
            .or_insert(SessionRunState {
                agent_run: None,
                live_active: false,
            });
        if let Some(agent_run) = &state.agent_run {
            return Err(StartRunError::AgentRunExists {
                run_id: agent_run.run_id.clone(),
            });
        }
        state.agent_run = Some(ActiveRun {
            run_id,
            cancel_token,
            requester: None,
        });
        Ok(())
    }

    pub(crate) fn start_live_delegation(
        &self,
        session_id: &str,
        run_id: String,
        cancel_token: CancellationToken,
    ) -> Result<(), StartRunError> {
        let _transition = self.lock_transition();
        let mut runs = self
            .runs_by_session
            .lock()
            .expect("active run lock poisoned");
        let Some(state) = runs.get_mut(session_id) else {
            return Err(StartRunError::LiveVoiceInteractionMissing);
        };
        if let Some(agent_run) = &state.agent_run {
            return Err(StartRunError::AgentRunExists {
                run_id: agent_run.run_id.clone(),
            });
        }
        state.agent_run = Some(ActiveRun {
            run_id,
            cancel_token,
            requester: None,
        });
        Ok(())
    }

    /// The connection streaming the active prompt run directly, if a prompt started it.
    pub(crate) fn agent_run_requester(&self, session_id: &str) -> Option<u64> {
        self.runs_by_session
            .lock()
            .expect("active run lock poisoned")
            .get(session_id)
            .and_then(|state| state.agent_run.as_ref())
            .and_then(|run| run.requester)
    }

    pub(crate) fn agent_run_id(&self, session_id: &str) -> Option<String> {
        self.runs_by_session
            .lock()
            .expect("active run lock poisoned")
            .get(session_id)
            .and_then(|state| state.agent_run.as_ref())
            .map(|run| run.run_id.clone())
    }

    pub(crate) fn cancel_agent_run(&self, session_id: &str) {
        let _ = self.cancel_agent_run_if_matches(session_id, None);
    }

    /// Cancels the active run only if its ID matches `expected_run_id` (or is
    /// legacy `None`), checking and cloning the token under one lock so a stale
    /// cancel can never cancel a newer run that replaced it.
    pub(crate) fn cancel_agent_run_if_matches(
        &self,
        session_id: &str,
        expected_run_id: Option<&str>,
    ) -> CancelAgentRunResult {
        let cancel_token = {
            let runs = self
                .runs_by_session
                .lock()
                .expect("active run lock poisoned");
            let Some(run) = runs
                .get(session_id)
                .and_then(|state| state.agent_run.as_ref())
            else {
                return CancelAgentRunResult::Absent;
            };
            if let Some(expected_run_id) = expected_run_id {
                if run.run_id != expected_run_id {
                    return CancelAgentRunResult::Stale {
                        active_run_id: run.run_id.clone(),
                    };
                }
            }
            run.cancel_token.clone()
        };
        cancel_token.cancel();
        CancelAgentRunResult::Cancelled
    }

    pub(crate) fn remove_agent_run(&self, session_id: &str, run_id: &str) -> bool {
        let mut runs = self
            .runs_by_session
            .lock()
            .expect("active run lock poisoned");
        let Some(state) = runs.get_mut(session_id) else {
            return false;
        };
        if state
            .agent_run
            .as_ref()
            .is_none_or(|run| run.run_id != run_id)
        {
            return false;
        }
        state.agent_run = None;
        if !state.live_active {
            runs.remove(session_id);
        }
        true
    }

    pub(super) fn finish_agent_run(
        &self,
        session_id: &str,
        run_id: &str,
        cleanup: impl FnOnce(),
    ) -> bool {
        let _transition = self.lock_transition();
        if !self.remove_agent_run(session_id, run_id) {
            return false;
        }
        cleanup();
        true
    }

    pub(crate) fn start_live(&self, session_id: &str) -> bool {
        let _transition = self.lock_transition();
        let mut runs = self
            .runs_by_session
            .lock()
            .expect("active run lock poisoned");
        if runs.contains_key(session_id) {
            return false;
        }
        runs.insert(
            session_id.to_string(),
            SessionRunState {
                agent_run: None,
                live_active: true,
            },
        );
        true
    }

    pub(crate) fn finish_live(&self, session_id: &str) {
        let _transition = self.lock_transition();
        let mut runs = self
            .runs_by_session
            .lock()
            .expect("active run lock poisoned");
        if let Some(state) = runs.get_mut(session_id) {
            state.live_active = false;
            if state.agent_run.is_none() {
                runs.remove(session_id);
            }
        }
        drop(runs);
        if let Some(services) = self.services.get().and_then(Weak::upgrade) {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move { services.trim_sessions().await });
            }
        }
    }

    pub(crate) fn is_active(&self, session_id: &str) -> bool {
        self.runs_by_session
            .lock()
            .expect("active run lock poisoned")
            .contains_key(session_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_runs_are_scoped_by_session() {
        let registry = ActiveRunRegistry::default();

        assert!(registry.start_live("one"));
        assert!(!registry.start_live("one"));
        assert!(registry.start_live("two"));

        registry.finish_live("one");
        assert!(registry.start_live("one"));
    }

    #[test]
    fn cancel_agent_run_if_matches_targets_only_the_named_run() {
        let registry = ActiveRunRegistry::default();
        let first_token = CancellationToken::new();
        registry
            .start_prompt_run("session", "run-1".into(), first_token.clone())
            .unwrap();

        assert_eq!(
            registry.cancel_agent_run_if_matches("session", Some("stale-run")),
            CancelAgentRunResult::Stale {
                active_run_id: "run-1".into()
            }
        );
        assert!(!first_token.is_cancelled());
        assert_eq!(
            registry.cancel_agent_run_if_matches("session", Some("run-1")),
            CancelAgentRunResult::Cancelled
        );
        assert!(first_token.is_cancelled());

        registry.remove_agent_run("session", "run-1");
        let second_token = CancellationToken::new();
        registry
            .start_prompt_run("session", "run-2".into(), second_token.clone())
            .unwrap();
        assert_eq!(
            registry.cancel_agent_run_if_matches("session", Some("run-1")),
            CancelAgentRunResult::Stale {
                active_run_id: "run-2".into()
            }
        );
        assert!(!second_token.is_cancelled());
        assert_eq!(
            registry.cancel_agent_run_if_matches("session", None),
            CancelAgentRunResult::Cancelled
        );
        assert!(second_token.is_cancelled());

        registry.remove_agent_run("session", "run-2");
        assert_eq!(
            registry.cancel_agent_run_if_matches("session", Some("run-2")),
            CancelAgentRunResult::Absent
        );
    }

    #[tokio::test]
    async fn prompt_and_live_runs_conflict() {
        let registry = ActiveRunRegistry::default();

        assert!(registry
            .start_prompt_run("session", "run".into(), CancellationToken::new(),)
            .is_ok());
        assert!(!registry.start_live("session"));

        registry.remove_agent_run("session", "run");
        assert!(registry.start_live("session"));
        assert!(matches!(
            registry.start_prompt_run("session", "run".into(), CancellationToken::new(),),
            Err(StartRunError::LiveVoiceInteractionExists)
        ));
    }

    #[tokio::test]
    async fn background_run_conflicts_with_agent_runs_and_keeps_live_state() {
        let registry = ActiveRunRegistry::default();
        assert!(registry.start_live("session"));
        assert!(registry
            .start_background_run("session", "background".into(), CancellationToken::new())
            .is_ok());
        assert!(matches!(
            registry.start_background_run("session", "second".into(), CancellationToken::new()),
            Err(StartRunError::AgentRunExists { .. })
        ));
        assert!(matches!(
            registry.start_prompt_run("session", "prompt".into(), CancellationToken::new()),
            Err(StartRunError::AgentRunExists { .. })
        ));
        registry.finish_live("session");
        assert_eq!(registry.agent_run_id("session"), Some("background".into()));
        assert!(registry.remove_agent_run("session", "background"));
        assert!(!registry.is_active("session"));
    }

    #[tokio::test]
    async fn live_delegation_shares_the_live_session_without_admitting_another_prompt() {
        let registry = ActiveRunRegistry::default();
        assert!(registry.start_live("session"));
        assert!(registry
            .start_live_delegation("session", "delegated".into(), CancellationToken::new(),)
            .is_ok());
        assert!(matches!(
            registry.start_prompt_run("session", "prompt".into(), CancellationToken::new(),),
            Err(StartRunError::AgentRunExists { .. })
        ));

        registry.finish_live("session");
        assert_eq!(registry.agent_run_id("session"), Some("delegated".into()));
    }

    #[test]
    fn finish_blocks_new_runs_until_cleanup_finishes() {
        let registry = ActiveRunRegistry::default();
        registry
            .start_background_run("session", "old".into(), CancellationToken::new())
            .unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let registry = &registry;
            let finishing = scope.spawn(move || {
                registry.finish_agent_run("session", "old", || {
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                })
            });
            entered_rx.recv().unwrap();
            let (entering_tx, entering_rx) = std::sync::mpsc::channel();
            let (started_tx, started_rx) = std::sync::mpsc::channel();
            let starting = scope.spawn(move || {
                entering_tx.send(()).unwrap();
                let result = registry.start_background_run(
                    "session",
                    "new".into(),
                    CancellationToken::new(),
                );
                started_tx.send(()).unwrap();
                result
            });
            entering_rx.recv().unwrap();
            let started_early = started_rx
                .recv_timeout(std::time::Duration::from_millis(200))
                .is_ok();
            release_tx.send(()).unwrap();
            assert!(finishing.join().unwrap());
            if !started_early {
                assert!(started_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .is_ok());
            }
            let started = starting.join().unwrap();
            assert!(!started_early, "new run started before cleanup finished");
            assert!(started.is_ok());
        });
        assert_eq!(registry.agent_run_id("session"), Some("new".into()));
    }
}
