//! Route session-only permission shortcuts through the shared selection flow.

use super::config_persistence::PermissionSelectionIntent;
use super::*;
use crate::backend_id::ThreadKey;

impl App {
    pub(super) fn permission_shortcut_owner(
        &self,
        app_server: &AppServerSession,
        backend: Option<crate::backend_id::BackendId>,
        thread_id: ThreadId,
    ) -> Option<ThreadKey> {
        let owner = backend?.thread(thread_id);
        (owner.backend_id == app_server.backend_id()
            && self.thread_views.current_key() == Some(owner)
            && self.chat_widget.thread_id() == Some(thread_id))
        .then_some(owner)
    }

    pub(super) async fn apply_permission_shortcut(
        &mut self,
        app_server: &mut AppServerSession,
        backend: Option<crate::backend_id::BackendId>,
        thread_id: ThreadId,
        selection: PermissionProfileSelection,
    ) {
        let Some(owner) = self.permission_shortcut_owner(app_server, backend, thread_id) else {
            return;
        };
        self.apply_permission_selection(
            app_server,
            owner.thread_id,
            PermissionSelectionIntent::Shortcut(selection),
        )
        .await;
        self.chat_widget.complete_permission_shortcut(thread_id);
    }
}
