//! The thread's server-confirmed permissions and the hold they place on waiting input.
//!
//! Waiting input (queued follow-ups, steers, a startup submission, an initial message) was written
//! for the permissions the thread held when the user wrote it. When those permissions change
//! while the input waits, it stays where the user can see it and is sent only by the user. The
//! fields are private so every change of the confirmed permissions passes through that rule.

use std::sync::Arc;

use crate::session_state::ConfirmedPermissions;
use crate::session_state::QueuedPermissions;
use crate::session_state::QueuedUnder;

#[derive(Debug, Default)]
pub(crate) struct PermissionState {
    confirmed: Option<Arc<ConfirmedPermissions>>,
    /// Waiting input saw a permission change. Cleared only once no waiting input remains.
    held: bool,
    /// What this client's own accepted request committed. A snapshot equal to it is the user's
    /// choice arriving, not a change made behind their back.
    own_commit: Option<QueuedPermissions>,
}

impl PermissionState {
    pub(crate) fn confirmed(&self) -> Option<&Arc<ConfirmedPermissions>> {
        self.confirmed.as_ref()
    }

    /// The permissions waiting input is compared on, `None` when they cannot be verified.
    pub(crate) fn compared(&self) -> Option<QueuedPermissions> {
        self.confirmed
            .as_deref()
            .and_then(ConfirmedPermissions::compared)
    }

    /// Replaces the confirmed permissions for the same thread.
    ///
    /// Returns true when this change newly holds waiting input. The first snapshot establishes
    /// the thread's permissions and is not a change: input written before it was written for
    /// the destination the launch configured.
    pub(crate) fn set_confirmed(
        &mut self,
        next: Option<Arc<ConfirmedPermissions>>,
        waiting_input: bool,
    ) -> bool {
        let next_compared = next.as_deref().and_then(ConfirmedPermissions::compared);
        // Unverifiable permissions on either side never prove that nothing changed.
        let current = self.compared();
        let changed = self.confirmed.is_some()
            && (current.is_none() || next_compared.is_none() || current != next_compared);
        // The exemption covers only the next snapshot: any other snapshot means another change
        // reached the thread first, and a later return to the same permissions is not ours.
        let chosen_here = next_compared.is_some() && self.own_commit.take() == next_compared;
        self.confirmed = next;
        changed && !chosen_here && waiting_input && self.hold()
    }

    /// Starts over for a different thread: its permissions are established, not changed.
    pub(crate) fn reset(&mut self, confirmed: Option<Arc<ConfirmedPermissions>>) {
        *self = Self {
            confirmed,
            ..Self::default()
        };
    }

    /// Records what this client's own accepted request committed, so its snapshot does not hold
    /// input the user queued for it.
    ///
    /// A commit equal to the current snapshot produces no notification, so it arms nothing.
    pub(crate) fn note_own_commit(&mut self, committed: QueuedPermissions) {
        self.own_commit = (self.compared().as_ref() != Some(&committed)).then_some(committed);
    }

    /// Holds waiting input. Returns true when it was not already held.
    fn hold(&mut self) -> bool {
        !std::mem::replace(&mut self.held, true)
    }

    /// Whether waiting input may be sent without the user. The hold ends only once nothing waits,
    /// which happens only through the user's own recall, send or clear, since every automatic
    /// sender asks here first.
    pub(crate) fn automatic_release(&mut self, waiting_input: bool) -> bool {
        if !waiting_input {
            self.held = false;
        }
        !self.held
    }

    /// The record a saved copy of the waiting input keeps.
    pub(crate) fn saved_record(&self) -> QueuedUnder {
        if self.confirmed.is_none() {
            return QueuedUnder::Unestablished;
        }
        match self.compared() {
            Some(permissions) if !self.held => QueuedUnder::Permissions(permissions),
            Some(_) | None => QueuedUnder::Held,
        }
    }
}

impl super::ChatWidget {
    pub(crate) fn confirmed_permissions(&self) -> Option<&ConfirmedPermissions> {
        self.permissions.confirmed().map(Arc::as_ref)
    }

    pub(crate) fn shared_confirmed_permissions(&self) -> Option<&Arc<ConfirmedPermissions>> {
        self.permissions.confirmed()
    }

    /// Applies a server snapshot of this thread's permissions, holding waiting input when they
    /// changed under it.
    pub(super) fn apply_confirmed_permissions(&mut self, next: Option<Arc<ConfirmedPermissions>>) {
        let waiting_input = self.has_waiting_input();
        if self.permissions.set_confirmed(next, waiting_input) {
            self.hold_waiting_input();
        }
    }

    /// Establishes another thread's permissions. Input waiting for that thread was written
    /// for it, so this is not a change.
    pub(super) fn reset_confirmed_permissions(&mut self, next: Option<Arc<ConfirmedPermissions>>) {
        self.permissions.reset(next);
    }

    /// Records what this client's accepted settings request committed on this thread.
    pub(crate) fn note_own_commit(&mut self, committed: QueuedPermissions) {
        self.permissions.note_own_commit(committed);
    }

    /// The record a saved copy of the waiting input keeps.
    pub(crate) fn queued_under(&self) -> QueuedUnder {
        self.permissions.saved_record()
    }

    /// Whether input the user wrote earlier is still waiting to be sent.
    pub(super) fn has_waiting_input(&self) -> bool {
        self.input_queue.has_waiting_input()
            || self.initial_user_message.is_some()
            || self.pending_image_submission.is_some()
            // The prompt copy is resent only while its turn start is unconfirmed; after that it
            // is history.
            || (self.input_queue.user_turn_pending_start && self.safety_buffering_prompt.is_some())
    }

    /// The release boundary every automatic sender of waiting input asks first.
    pub(super) fn waiting_input_released(&mut self) -> bool {
        let waiting_input = self.has_waiting_input();
        self.permissions.automatic_release(waiting_input)
    }

    /// Holds waiting input after its permissions changed or could not be verified.
    pub(super) fn hold_waiting_input(&mut self) {
        self.permissions.hold();
        self.requeue_image_submission();
        self.queue_initial_user_message();
        self.cancel_startup_submission();
        // An interrupt then returns the steers to the composer instead of resending them.
        self.input_queue.submit_pending_steers_after_interrupt = false;
        self.input_queue.recovered_queue = true;
        self.show_held_input_notice();
    }

    /// Moves the launch message into the visible queue, where only the user can send it.
    pub(super) fn queue_initial_user_message(&mut self) {
        if let Some(message) = self.initial_user_message.take() {
            self.input_queue
                .queued_user_messages
                .push_front(super::QueuedUserMessage::new(
                    message,
                    crate::bottom_pane::QueuedInputAction::Literal,
                ));
            self.input_queue
                .queued_user_message_history_records
                .push_front(super::UserMessageHistoryRecord::UserMessageText);
            self.refresh_pending_input_preview();
        }
    }

    fn show_held_input_notice(&mut self) {
        self.add_error_message(
            "Permissions changed while these messages were waiting. Check /permissions before sending."
                .into(),
        );
        self.refresh_pending_input_preview();
        self.request_redraw();
    }

    #[cfg(test)]
    pub(crate) fn set_confirmed_permissions_for_test(
        &mut self,
        confirmed: Option<Arc<ConfirmedPermissions>>,
    ) {
        self.permissions.reset(confirmed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_app_server_protocol::AskForApproval;
    use codex_protocol::config_types::ApprovalsReviewer;
    use codex_protocol::models::PermissionProfile;
    use codex_utils_absolute_path::test_support::PathExt;
    use codex_utils_absolute_path::test_support::test_path_buf;
    use pretty_assertions::assert_eq;

    fn confirmed(scope: Option<&str>) -> Option<Arc<ConfirmedPermissions>> {
        Some(Arc::new(ConfirmedPermissions {
            block_directory_fork: false,
            profile: PermissionProfile::read_only(),
            active: None,
            policy: AskForApproval::Never,
            reviewer: ApprovalsReviewer::User,
            cwd: test_path_buf("/tmp/project").abs().into(),
            roots: Vec::new(),
            scope: scope.map(str::to_string),
        }))
    }

    fn compared(scope: &str) -> QueuedPermissions {
        confirmed(Some(scope)).unwrap().compared().unwrap()
    }

    #[test]
    fn a_change_holds_only_waiting_input_and_only_until_nothing_waits() {
        let mut state = PermissionState::default();
        // The first snapshot establishes the thread's permissions.
        assert!(!state.set_confirmed(confirmed(Some("a")), /*waiting_input*/ true));
        assert!(!state.set_confirmed(confirmed(Some("a")), /*waiting_input*/ true));
        assert!(!state.set_confirmed(confirmed(Some("b")), /*waiting_input*/ false));
        assert!(state.automatic_release(/*waiting_input*/ true));

        assert!(state.set_confirmed(confirmed(Some("a")), /*waiting_input*/ true));
        // Reverting does not lift the hold.
        assert!(!state.set_confirmed(confirmed(Some("b")), /*waiting_input*/ true));
        assert!(!state.automatic_release(/*waiting_input*/ true));
        assert_eq!(state.saved_record(), QueuedUnder::Held);
        assert!(state.automatic_release(/*waiting_input*/ false));
        assert_eq!(
            state.saved_record(),
            QueuedUnder::Permissions(compared("b"))
        );
    }

    #[test]
    fn unverifiable_permissions_never_compare_equal() {
        let mut state = PermissionState::default();
        assert!(!state.set_confirmed(confirmed(None), /*waiting_input*/ true));
        assert!(state.set_confirmed(confirmed(None), /*waiting_input*/ true));
        assert_eq!(state.saved_record(), QueuedUnder::Held);

        let mut state = PermissionState::default();
        assert_eq!(state.saved_record(), QueuedUnder::Unestablished);
        state.set_confirmed(confirmed(Some("a")), /*waiting_input*/ false);
        assert!(state.set_confirmed(confirmed(None), /*waiting_input*/ true));
    }

    #[test]
    fn only_this_clients_own_commit_arrives_without_holding() {
        let mut state = PermissionState::default();
        state.set_confirmed(confirmed(Some("a")), /*waiting_input*/ false);
        state.note_own_commit(compared("b"));
        assert!(!state.set_confirmed(confirmed(Some("b")), /*waiting_input*/ true));
        assert!(state.automatic_release(/*waiting_input*/ true));

        // Another client's change after the commit still holds.
        state.note_own_commit(compared("c"));
        assert!(state.set_confirmed(confirmed(Some("d")), /*waiting_input*/ true));
        assert!(!state.automatic_release(/*waiting_input*/ true));
    }

    #[test]
    fn an_own_commit_exempts_only_the_snapshot_that_follows_it() {
        let mut state = PermissionState::default();
        state.set_confirmed(confirmed(Some("a")), /*waiting_input*/ false);
        // Another client's snapshot arrives first; a later return to the committed permissions
        // is not this client's choice.
        state.note_own_commit(compared("b"));
        assert!(state.set_confirmed(confirmed(Some("c")), /*waiting_input*/ true));
        assert!(!state.set_confirmed(confirmed(Some("b")), /*waiting_input*/ true));
        assert!(!state.automatic_release(/*waiting_input*/ true));

        // A commit that matches the current snapshot produces no notification and arms nothing.
        let mut state = PermissionState::default();
        state.set_confirmed(confirmed(Some("a")), /*waiting_input*/ false);
        state.note_own_commit(compared("a"));
        assert!(state.set_confirmed(confirmed(Some("b")), /*waiting_input*/ true));
        let mut state = PermissionState::default();
        state.set_confirmed(confirmed(Some("a")), /*waiting_input*/ false);
        state.note_own_commit(compared("a"));
        state.set_confirmed(confirmed(Some("b")), /*waiting_input*/ false);
        assert!(state.set_confirmed(confirmed(Some("a")), /*waiting_input*/ true));
    }

    #[test]
    fn a_saved_copy_keeps_any_change_it_saw() {
        let mut saved = QueuedUnder::Permissions(compared("a"));
        saved.observe(Some(compared("a")));
        assert!(saved.permits(Some(&compared("a"))));
        saved.observe(Some(compared("b")));
        saved.observe(Some(compared("a")));
        assert_eq!(saved, QueuedUnder::Held);
        saved.rebind_to_own_commit(compared("a"));
        assert!(!saved.permits(Some(&compared("a"))));

        let mut unverifiable = QueuedUnder::Permissions(compared("a"));
        unverifiable.observe(/*current*/ None);
        assert_eq!(unverifiable, QueuedUnder::Held);

        let mut unestablished = QueuedUnder::Unestablished;
        assert!(unestablished.permits(/*current*/ None));
        unestablished.observe(Some(compared("a")));
        assert!(unestablished.permits(Some(&compared("a"))));
        assert!(!unestablished.permits(Some(&compared("b"))));
    }
}
