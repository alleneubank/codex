//! Activates an admitted task's plugin selection without changing pending settings.

use crate::McpRefreshReason;
use std::sync::Arc;

use super::Session;
use super::turn_context::TurnContext;

impl Session {
    pub(crate) async fn activate_plugin_selection(&self, turn_context: &TurnContext) {
        let config = {
            let mut state = self.state.lock().await;
            if state.active_disabled_plugin_ids != turn_context.disabled_plugin_ids {
                state.active_disabled_plugin_ids = turn_context.disabled_plugin_ids.clone();
                self.mark_mcp_runtime_dirty(McpRefreshReason::DisabledPluginSelectionChanged);
            }
            Arc::clone(&state.session_configuration.original_config_do_not_use)
        };
        // Another process can update plugin roots and their approvals without notifying us.
        self.refresh_hooks_with_plugin_state(config, /*plugin_selection_only*/ true)
            .await;
    }
}
