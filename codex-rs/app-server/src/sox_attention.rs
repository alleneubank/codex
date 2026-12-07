//! Read-only projection of the main thread's native request ownership.
//! The request table orders open, close, and turn observations before fan-out.
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::OnceLock;

use codex_app_server_protocol::ClientResponsePayload;
use codex_app_server_protocol::CommandExecutionApprovalDecision;
use codex_app_server_protocol::FileChangeApprovalDecision;
use codex_app_server_protocol::NetworkPolicyRuleAction;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::Result as RequestResult;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ServerRequest;
use codex_app_server_protocol::ServerResponse;
use codex_app_server_protocol::TurnStatus;
use serde::Serialize;
use tokio::sync::watch;

use crate::outgoing_message::ConnectionId;

const WAIT_LIMIT: usize = 16;

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Adapter {
    CodexTui,
    CodexAppServer,
}

pub(crate) struct Feed {
    config: Config,
    connection: OnceLock<ConnectionId>,
    main: Mutex<MainState>,
}

struct Config {
    socket: PathBuf,
    backing: String,
    adapter: Adapter,
}

enum MainState {
    Unbound,
    Unavailable,
    Managed(Main),
}

struct Main {
    session: String,
    state: Publication,
    sender: watch::Sender<Publication>,
}

#[derive(Clone, Serialize)]
struct Snapshot {
    seq: u64,
    turn_id: Option<String>,
    phase: Phase,
    waits: Vec<Wait>,
}

#[derive(Clone)]
struct Publication {
    snapshot: Snapshot,
    complete: bool,
    event: Option<Transition>,
}

#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Idle,
    Working,
    Done,
    Interrupted,
    Error,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Question,
    Permission,
}

#[derive(Clone, Serialize)]
struct Wait {
    wait_id: String,
    kind: Kind,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Disposition {
    Answered,
    Granted,
    Denied,
    Cancelled,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "snake_case")]
enum Transition {
    TurnStart {},
    WaitOpen(Wait),
    WaitClose {
        wait_id: String,
        disposition: Disposition,
    },
    TurnEnd {
        outcome: Phase,
        wait_ids: Vec<String>,
    },
}

impl Feed {
    pub(crate) fn from_env(adapter: Adapter) -> Option<Self> {
        if !cfg!(unix) {
            return None;
        }
        let home = std::env::var_os("SOX_HOME").map(PathBuf::from)?;
        let backing = std::env::var("ZMX_SESSION").ok()?;
        if !home.is_absolute() || !valid_id(&backing) {
            return None;
        }
        Some(Self {
            config: Config {
                socket: home.join("sox.sock"),
                backing,
                adapter,
            },
            connection: OnceLock::new(),
            main: Mutex::new(MainState::Unbound),
        })
    }

    pub(crate) fn claim_connection(&self, connection: ConnectionId) {
        let _ = self.connection.set(connection);
    }

    pub(crate) fn register(&self, connection: ConnectionId, response: &ClientResponsePayload) {
        if !matches!(self.config.adapter, Adapter::CodexAppServer)
            || self.connection.get() != Some(&connection)
        {
            return;
        }
        let thread = match response {
            ClientResponsePayload::ThreadStart(response) => &response.thread,
            ClientResponsePayload::ThreadResume(response) => &response.thread,
            ClientResponsePayload::ThreadFork(response) => &response.thread,
            _ => return,
        };
        if thread.ephemeral {
            return;
        }
        let idle = !matches!(
            thread.status,
            codex_app_server_protocol::ThreadStatus::Active { .. }
        );
        self.select_main(Some(&thread.id), idle);
    }

    pub(crate) fn select_tui_primary(&self, session: Option<&str>, idle: bool) {
        if matches!(self.config.adapter, Adapter::CodexTui) {
            self.select_main(session, idle);
        }
    }

    fn lock_main(&self) -> Option<MutexGuard<'_, MainState>> {
        match self.main.lock() {
            Ok(main) => Some(main),
            Err(poisoned) => {
                // Dropping the publisher ends the stream and lets the broker
                // retain the last projection it proved.
                *poisoned.into_inner() = MainState::Unavailable;
                None
            }
        }
    }

    fn select_main(&self, session: Option<&str>, idle: bool) {
        let Some(mut main) = self.lock_main() else {
            return;
        };
        match &mut *main {
            MainState::Managed(current) if session == Some(current.session.as_str()) => return,
            MainState::Managed(current) => {
                // The original birth no longer proves a single native session.
                // Preserve its last proved wait while the broker fences sends.
                current.unavailable();
                *main = MainState::Unavailable;
                return;
            }
            MainState::Unavailable => return,
            MainState::Unbound => {}
        }
        let Some(session) = session.filter(|id| valid_id(id)) else {
            return;
        };
        if !idle {
            // An already active thread may own waits outside this launch.
            *main = MainState::Unavailable;
            return;
        }
        let state = Publication {
            snapshot: Snapshot {
                seq: 0,
                turn_id: None,
                phase: Phase::Idle,
                waits: Vec::new(),
            },
            complete: true,
            event: None,
        };
        let (sender, receiver) = watch::channel(state.clone());
        #[cfg(unix)]
        tokio::spawn(transport::publish(
            self.config.socket.clone(),
            self.config.backing.clone(),
            self.config.adapter,
            session.to_owned(),
            receiver,
        ));
        #[cfg(not(unix))]
        drop(receiver);
        *main = MainState::Managed(Main {
            session: session.to_owned(),
            state,
            sender,
        });
    }

    pub(crate) fn observe_turn<'a>(
        &self,
        notification: &ServerNotification,
        pending: impl Iterator<Item = &'a ServerRequest>,
    ) {
        let (session, turn, is_start) = match notification {
            ServerNotification::TurnStarted(notification) => {
                (&notification.thread_id, &notification.turn, true)
            }
            ServerNotification::TurnCompleted(notification) => {
                (&notification.thread_id, &notification.turn, false)
            }
            _ => return,
        };
        let Some(mut guard) = self.lock_main() else {
            return;
        };
        let MainState::Managed(main) = &mut *guard else {
            return;
        };
        if main.session != *session {
            return;
        }
        if !valid_id(&turn.id) {
            main.unavailable();
            return;
        }
        if is_start {
            let state = &mut main.state;
            let previous = &state.snapshot;
            if previous.phase == Phase::Working && previous.turn_id.as_ref() == Some(&turn.id) {
                return;
            }
            let waits = wait_set(pending, session, &turn.id);
            let complete = waits.is_some();
            let start_delta = state.complete
                && previous.phase != Phase::Working
                && waits.as_ref().is_some_and(Vec::is_empty);
            state.snapshot.turn_id = Some(turn.id.clone());
            state.snapshot.phase = Phase::Working;
            state.snapshot.waits = waits.unwrap_or_default();
            main.update(complete, start_delta.then_some(Transition::TurnStart {}));
        } else if main.state.snapshot.turn_id.as_ref() == Some(&turn.id)
            && main.state.snapshot.phase == Phase::Working
        {
            let outcome = match turn.status {
                TurnStatus::Completed => Phase::Done,
                TurnStatus::Interrupted => Phase::Interrupted,
                TurnStatus::Failed => Phase::Error,
                TurnStatus::InProgress => {
                    main.unavailable();
                    return;
                }
            };
            main.state.snapshot.phase = outcome;
            let waits = std::mem::take(&mut main.state.snapshot.waits);
            let event = main.state.complete.then(|| Transition::TurnEnd {
                outcome,
                wait_ids: waits.into_iter().map(|wait| wait.wait_id).collect(),
            });
            main.update(true, event);
        }
    }

    pub(crate) fn cancel_thread(&self, session: &str) {
        let Some(mut guard) = self.lock_main() else {
            return;
        };
        if let MainState::Managed(main) = &mut *guard
            && main.session == session
        {
            main.unavailable();
        }
    }

    pub(crate) fn observe_open<'a>(
        &self,
        request: &ServerRequest,
        pending: impl Iterator<Item = &'a ServerRequest>,
    ) {
        let event = request_info(request).map(|(_, _, wait)| Transition::WaitOpen(wait));
        self.observe_wait(request, pending, event);
    }

    pub(crate) fn observe_close<'a>(
        &self,
        request: &ServerRequest,
        pending: impl Iterator<Item = &'a ServerRequest>,
        result: Option<&RequestResult>,
    ) {
        let event = request_info(request).map(|(_, _, wait)| Transition::WaitClose {
            wait_id: wait.wait_id,
            disposition: disposition(request, result),
        });
        self.observe_wait(request, pending, event);
    }

    fn observe_wait<'a>(
        &self,
        request: &ServerRequest,
        pending: impl Iterator<Item = &'a ServerRequest>,
        event: Option<Transition>,
    ) {
        let Some((session, turn, _)) = request_info(request) else {
            return;
        };
        let Some(mut guard) = self.lock_main() else {
            return;
        };
        let MainState::Managed(main) = &mut *guard else {
            return;
        };
        if main.session != session {
            return;
        }
        let state = &mut main.state;
        if state.snapshot.phase != Phase::Working || state.snapshot.turn_id.as_deref() != Some(turn)
        {
            return;
        }
        let Some(waits) = wait_set(pending, session, turn) else {
            main.unavailable();
            return;
        };
        state.snapshot.waits = waits;
        let event = if state.complete { event } else { None };
        main.update(true, event);
    }
}

impl Main {
    fn unavailable(&mut self) {
        if self.state.complete {
            self.update(false, None);
        }
    }

    fn update(&mut self, complete: bool, event: Option<Transition>) {
        if let Some(seq) = self.state.snapshot.seq.checked_add(1) {
            self.state.snapshot.seq = seq;
            self.state.complete = complete;
            self.state.event = event;
        } else {
            self.state.complete = false;
            self.state.event = None;
        }
        self.sender.send_replace(self.state.clone());
    }
}

fn wait_set<'a>(
    pending: impl Iterator<Item = &'a ServerRequest>,
    session: &str,
    turn: &str,
) -> Option<Vec<Wait>> {
    let mut waits = pending
        .filter_map(request_info)
        .filter(|(other_session, other_turn, _)| *other_session == session && *other_turn == turn)
        .map(|(_, _, wait)| wait)
        .take(WAIT_LIMIT + 1)
        .collect::<Vec<_>>();
    if waits.len() > WAIT_LIMIT {
        return None;
    }
    waits.sort_unstable_by(|left, right| left.wait_id.cmp(&right.wait_id));
    Some(waits)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|byte| byte.is_ascii_graphic())
}

fn request_info(request: &ServerRequest) -> Option<(&str, &str, Wait)> {
    let (session, turn, kind) = match request {
        ServerRequest::ToolRequestUserInput { params, .. } if params.is_blocking => {
            (&params.thread_id, &params.turn_id, Kind::Question)
        }
        ServerRequest::CommandExecutionRequestApproval { params, .. } => {
            (&params.thread_id, &params.turn_id, Kind::Permission)
        }
        ServerRequest::FileChangeRequestApproval { params, .. } => {
            (&params.thread_id, &params.turn_id, Kind::Permission)
        }
        ServerRequest::PermissionsRequestApproval { params, .. } => {
            (&params.thread_id, &params.turn_id, Kind::Permission)
        }
        _ => return None,
    };
    let RequestId::Integer(id) = request.id() else {
        return None;
    };
    Some((
        session,
        turn,
        Wait {
            wait_id: id.to_string(),
            kind,
        },
    ))
}

fn disposition(request: &ServerRequest, result: Option<&RequestResult>) -> Disposition {
    let Some(response) =
        result.and_then(|result| request.response_from_result(result.clone()).ok())
    else {
        return Disposition::Cancelled;
    };
    match response {
        ServerResponse::ToolRequestUserInput { .. } => Disposition::Answered,
        ServerResponse::CommandExecutionRequestApproval { response, .. } => match response.decision
        {
            CommandExecutionApprovalDecision::Decline => Disposition::Denied,
            CommandExecutionApprovalDecision::Cancel => Disposition::Cancelled,
            CommandExecutionApprovalDecision::ApplyNetworkPolicyAmendment {
                network_policy_amendment,
            } => match network_policy_amendment.action {
                NetworkPolicyRuleAction::Allow => Disposition::Granted,
                NetworkPolicyRuleAction::Deny => Disposition::Denied,
            },
            CommandExecutionApprovalDecision::Accept
            | CommandExecutionApprovalDecision::AcceptForSession
            | CommandExecutionApprovalDecision::AcceptWithExecpolicyAmendment { .. } => {
                Disposition::Granted
            }
        },
        ServerResponse::FileChangeRequestApproval { response, .. } => match response.decision {
            FileChangeApprovalDecision::Decline => Disposition::Denied,
            FileChangeApprovalDecision::Cancel => Disposition::Cancelled,
            FileChangeApprovalDecision::Accept | FileChangeApprovalDecision::AcceptForSession => {
                Disposition::Granted
            }
        },
        ServerResponse::PermissionsRequestApproval { response, .. } => {
            if response.permissions == Default::default() {
                Disposition::Denied
            } else {
                Disposition::Granted
            }
        }
        _ => Disposition::Cancelled,
    }
}

#[cfg(unix)]
#[path = "sox_attention_transport.rs"]
mod transport;

#[cfg(test)]
mod tests {
    use super::*;
    use codex_app_server_protocol::ToolRequestUserInputParams;
    use codex_app_server_protocol::Turn;
    use codex_app_server_protocol::TurnCompletedNotification;
    use codex_app_server_protocol::TurnItemsView;
    use codex_app_server_protocol::TurnStartedNotification;
    use pretty_assertions::assert_eq;

    fn turn(id: &str, status: TurnStatus) -> Turn {
        Turn {
            id: id.to_owned(),
            client_turn_id: None,
            root_turn_id: None,
            items: Vec::new(),
            items_view: TurnItemsView::NotLoaded,
            status,
            error: None,
            started_at: None,
            completed_at: None,
            duration_ms: None,
        }
    }

    fn feed_at(seq: u64) -> (Feed, watch::Receiver<Publication>) {
        let state = Publication {
            snapshot: Snapshot {
                seq,
                turn_id: Some("previous".to_owned()),
                phase: Phase::Working,
                waits: Vec::new(),
            },
            complete: true,
            event: None,
        };
        let (sender, receiver) = watch::channel(state.clone());
        let feed = Feed {
            config: Config {
                socket: PathBuf::new(),
                backing: String::new(),
                adapter: Adapter::CodexTui,
            },
            connection: OnceLock::new(),
            main: Mutex::new(MainState::Managed(Main {
                session: "main".to_owned(),
                state,
                sender,
            })),
        };
        (feed, receiver)
    }

    #[test]
    fn poisoned_owner_withdraws_publication() {
        let (feed, receiver) = feed_at(1);
        let result = std::panic::catch_unwind(|| {
            let Ok(_guard) = feed.main.lock() else {
                return;
            };
            panic!("simulate failure while updating the native projection");
        });
        assert!(result.is_err());

        feed.cancel_thread("main");

        assert!(receiver.has_changed().is_err());
    }

    #[test]
    fn exhausted_revision_withdraws_completeness() {
        let (feed, receiver) = feed_at(u64::MAX);
        let started = ServerNotification::TurnStarted(TurnStartedNotification {
            thread_id: "main".to_owned(),
            turn: turn("current", TurnStatus::InProgress),
        });

        feed.observe_turn(&started, std::iter::empty());

        let publication = receiver.borrow();
        assert!(!publication.complete);
        assert_eq!(publication.snapshot.seq, u64::MAX);
        assert!(publication.event.is_none());
    }

    #[test]
    fn late_completion_keeps_the_newer_turn_and_its_pending_question() {
        let (feed, receiver) = feed_at(1);
        let question = ServerRequest::ToolRequestUserInput {
            request_id: RequestId::Integer(17),
            params: ToolRequestUserInputParams {
                thread_id: "main".to_owned(),
                turn_id: "current".to_owned(),
                item_id: "question".to_owned(),
                questions: Vec::new(),
                is_blocking: true,
                auto_resolution_ms: None,
            },
        };
        let started = ServerNotification::TurnStarted(TurnStartedNotification {
            thread_id: "main".to_owned(),
            turn: turn("current", TurnStatus::InProgress),
        });
        let completed = ServerNotification::TurnCompleted(TurnCompletedNotification {
            thread_id: "main".to_owned(),
            turn: turn("previous", TurnStatus::Completed),
        });

        feed.observe_turn(&started, std::iter::empty());
        feed.observe_open(&question, std::iter::once(&question));
        let observed = receiver.borrow().snapshot.seq;
        feed.observe_turn(&completed, std::iter::once(&question));

        let publication = receiver.borrow();
        assert!(publication.complete);
        assert_eq!(publication.snapshot.seq, observed);
        assert_eq!(publication.snapshot.turn_id.as_deref(), Some("current"));
        assert_eq!(publication.snapshot.waits.len(), 1);
        assert_eq!(publication.snapshot.waits[0].wait_id, "17");
    }
}
