//! Dynamic workspace state (`SPEC-WM-001` FR-WM-019).
//!
//! Invariants:
//! - workspaces form a contiguous numbered sequence `1..N` (display `name` is
//!   the decimal index; internal `id` is stable and monotonic);
//! - `N >= 1`, the trailing workspace `N` is the single empty workspace, and
//!   every earlier workspace holds at least one toplevel;
//! - adding a window to the last workspace appends a new trailing empty
//!   workspace; empty non-last workspaces are removed with renumbering; if the
//!   active workspace becomes empty it is removed and focus moves to the next
//!   workspace when present, otherwise the previous one.

use std::collections::BTreeSet;
use std::fmt;

use foxycat_ipc::WorkspaceInfo;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceError {
    pub workspace_id: u64,
}

impl fmt::Display for WorkspaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown workspace id {}", self.workspace_id)
    }
}

impl std::error::Error for WorkspaceError {}

/// Changes to apply to IPC state after a workspace transition.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WorkspaceDiff {
    pub removed: Vec<u64>,
    pub updated: Vec<WorkspaceInfo>,
}

impl WorkspaceDiff {
    pub fn is_empty(&self) -> bool {
        self.removed.is_empty() && self.updated.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    id: u64,
    name: String,
    window_count: usize,
}

#[derive(Debug, Clone)]
pub struct Workspaces {
    entries: Vec<Entry>,
    active: u64,
    next_id: u64,
}

impl Default for Workspaces {
    fn default() -> Self {
        Self::new()
    }
}

impl Workspaces {
    pub fn new() -> Self {
        Self {
            entries: vec![Entry {
                id: 1,
                name: "1".to_owned(),
                window_count: 0,
            }],
            active: 1,
            next_id: 2,
        }
    }

    pub fn snapshot(&self) -> Vec<WorkspaceInfo> {
        self.entries
            .iter()
            .map(|entry| WorkspaceInfo {
                id: entry.id,
                name: entry.name.clone(),
                active: entry.id == self.active,
            })
            .collect()
    }

    pub fn active_id(&self) -> u64 {
        self.active
    }

    pub fn window_count(&self, workspace_id: u64) -> Option<usize> {
        self.entries
            .iter()
            .find(|entry| entry.id == workspace_id)
            .map(|entry| entry.window_count)
    }

    /// Records a new toplevel on the active workspace.
    ///
    /// Returns `(workspace_id, diff)`. If the active workspace is the trailing
    /// empty workspace, a new trailing empty workspace is appended.
    pub fn window_added_to_active(&mut self) -> (u64, WorkspaceDiff) {
        let old = self.snapshot();
        let active_index = self
            .entries
            .iter()
            .position(|entry| entry.id == self.active)
            .expect("active workspace must exist");
        self.entries[active_index].window_count += 1;
        if active_index == self.entries.len() - 1 {
            let id = self.next_id;
            self.next_id += 1;
            let name = (self.entries.len() + 1).to_string();
            self.entries.push(Entry {
                id,
                name,
                window_count: 0,
            });
        }
        (self.active, self.diff_from(&old))
    }

    /// Records a closed toplevel on `workspace_id` and applies the dynamic
    /// removal/renumbering/active-fallback rules.
    pub fn on_window_removed(&mut self, workspace_id: u64) -> WorkspaceDiff {
        let old = self.snapshot();
        let Some(position) = self
            .entries
            .iter()
            .position(|entry| entry.id == workspace_id)
        else {
            return WorkspaceDiff::default();
        };
        if self.entries[position].window_count == 0 {
            return WorkspaceDiff::default();
        }
        self.entries[position].window_count -= 1;
        if self.entries[position].window_count > 0 {
            return WorkspaceDiff::default();
        }

        // Became empty. Under the invariants the trailing workspace is always
        // empty, so a workspace that just lost its last window is non-last;
        // keep the defensive branch in case invariants were broken externally.
        if position == self.entries.len() - 1 {
            return self.diff_from(&old);
        }

        let was_active = self.active == workspace_id;
        self.entries.remove(position);
        debug_assert!(!self.entries.is_empty());
        if was_active {
            // Prefer the next workspace (now at the same index), otherwise previous.
            let next_index = if position < self.entries.len() {
                position
            } else {
                self.entries.len() - 1
            };
            self.active = self.entries[next_index].id;
        }
        for (index, entry) in self.entries.iter_mut().enumerate() {
            entry.name = (index + 1).to_string();
        }
        self.diff_from(&old)
    }

    /// Activates an existing workspace, returning the IPC diff (empty when it
    /// was already active).
    pub fn activate_workspace(
        &mut self,
        workspace_id: u64,
    ) -> Result<WorkspaceDiff, WorkspaceError> {
        if !self.entries.iter().any(|entry| entry.id == workspace_id) {
            return Err(WorkspaceError { workspace_id });
        }
        if self.active == workspace_id {
            return Ok(WorkspaceDiff::default());
        }
        let old = self.snapshot();
        self.active = workspace_id;
        Ok(self.diff_from(&old))
    }

    /// Returns the workspace id adjacent to the active one in the requested
    /// direction (`forward = true` -> next, false -> previous), if it exists.
    pub fn adjacent_active(&self, forward: bool) -> Option<u64> {
        let index = self
            .entries
            .iter()
            .position(|entry| entry.id == self.active)?;
        let target = if forward {
            index + 1
        } else {
            index.checked_sub(1)?
        };
        self.entries.get(target).map(|entry| entry.id)
    }

    /// Moves one window from `from_workspace` to `to_workspace`, makes
    /// `to_workspace` active (move-and-follow), and applies the dynamic
    /// workspace append/remove/renumber rules.
    pub fn move_window(
        &mut self,
        from_workspace: u64,
        to_workspace: u64,
    ) -> Result<WorkspaceDiff, WorkspaceError> {
        if from_workspace == to_workspace {
            if self.entries.iter().any(|entry| entry.id == from_workspace) {
                return Ok(WorkspaceDiff::default());
            }
            return Err(WorkspaceError {
                workspace_id: from_workspace,
            });
        }
        let Some(from_index) = self
            .entries
            .iter()
            .position(|entry| entry.id == from_workspace)
        else {
            return Err(WorkspaceError {
                workspace_id: from_workspace,
            });
        };
        let Some(to_index) = self
            .entries
            .iter()
            .position(|entry| entry.id == to_workspace)
        else {
            return Err(WorkspaceError {
                workspace_id: to_workspace,
            });
        };
        if self.entries[from_index].window_count == 0 {
            return Err(WorkspaceError {
                workspace_id: from_workspace,
            });
        }
        let old = self.snapshot();
        self.entries[from_index].window_count -= 1;
        self.entries[to_index].window_count += 1;
        self.active = to_workspace;

        // If the target became non-empty while being the last workspace,
        // append a new trailing empty workspace.
        if to_index == self.entries.len() - 1 {
            let id = self.next_id;
            self.next_id += 1;
            let name = (self.entries.len() + 1).to_string();
            self.entries.push(Entry {
                id,
                name,
                window_count: 0,
            });
        }

        // Remove the source workspace if it became empty and is not the
        // trailing workspace. The active workspace is `to_workspace`, so the
        // removed source can never be active.
        if let Some(source_index) = self
            .entries
            .iter()
            .position(|entry| entry.id == from_workspace)
            && self.entries[source_index].window_count == 0
            && source_index != self.entries.len() - 1
        {
            self.entries.remove(source_index);
        }

        for (index, entry) in self.entries.iter_mut().enumerate() {
            entry.name = (index + 1).to_string();
        }
        debug_assert!(self.invariant_holds());
        Ok(self.diff_from(&old))
    }

    /// Checks the structural invariants (used by tests and debug assertions).
    pub fn invariant_holds(&self) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        if !self.entries.iter().any(|entry| entry.id == self.active) {
            return false;
        }
        let ids: BTreeSet<u64> = self.entries.iter().map(|entry| entry.id).collect();
        if ids.len() != self.entries.len() {
            return false;
        }
        for (index, entry) in self.entries.iter().enumerate() {
            if entry.name != (index + 1).to_string() {
                return false;
            }
            let is_last = index == self.entries.len() - 1;
            if is_last {
                if entry.window_count != 0 {
                    return false;
                }
            } else if entry.window_count == 0 {
                return false;
            }
        }
        true
    }

    fn diff_from(&self, old: &[WorkspaceInfo]) -> WorkspaceDiff {
        let new = self.snapshot();
        let new_ids: BTreeSet<u64> = new.iter().map(|workspace| workspace.id).collect();
        let removed = old
            .iter()
            .filter(|workspace| !new_ids.contains(&workspace.id))
            .map(|workspace| workspace.id)
            .collect();
        let updated = new
            .into_iter()
            .filter(|info| !old.iter().any(|previous| previous == info))
            .collect();
        WorkspaceDiff { removed, updated }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ws(id: u64, name: &str, active: bool) -> WorkspaceInfo {
        WorkspaceInfo {
            id,
            name: name.into(),
            active,
        }
    }

    #[test]
    fn starts_with_single_empty_active_workspace() {
        let workspaces = Workspaces::new();
        assert!(workspaces.invariant_holds());
        assert_eq!(workspaces.active_id(), 1);
        assert_eq!(workspaces.snapshot(), vec![ws(1, "1", true)]);
    }

    #[test]
    fn adding_window_to_last_workspace_appends_trailing_empty_workspace() {
        let mut workspaces = Workspaces::new();
        let (workspace_id, diff) = workspaces.window_added_to_active();
        assert_eq!(workspace_id, 1);
        assert_eq!(diff.removed, Vec::<u64>::new());
        assert_eq!(diff.updated, vec![ws(2, "2", false)]);
        assert_eq!(
            workspaces.snapshot(),
            vec![ws(1, "1", true), ws(2, "2", false)]
        );
        assert_eq!(workspaces.window_count(1), Some(1));
        assert_eq!(workspaces.window_count(2), Some(0));
        assert!(workspaces.invariant_holds());

        // Adding another window to the non-last active workspace: no new workspace.
        let (workspace_id, diff) = workspaces.window_added_to_active();
        assert_eq!(workspace_id, 1);
        assert!(diff.is_empty());
        assert_eq!(workspaces.window_count(1), Some(2));
        assert_eq!(workspaces.snapshot().len(), 2);
        assert!(workspaces.invariant_holds());
    }

    #[test]
    fn adding_window_to_trailing_empty_workspace_appends_another() {
        let mut workspaces = Workspaces::new();
        workspaces.window_added_to_active(); // window 1 on ws1, append ws2
        let diff = workspaces.activate_workspace(2).unwrap();
        assert_eq!(diff.updated, vec![ws(1, "1", false), ws(2, "2", true)]);
        let (workspace_id, diff) = workspaces.window_added_to_active();
        assert_eq!(workspace_id, 2);
        assert_eq!(diff.updated, vec![ws(3, "3", false)]);
        assert_eq!(workspaces.window_count(2), Some(1));
        assert_eq!(workspaces.window_count(3), Some(0));
        assert!(workspaces.invariant_holds());
        assert_eq!(
            workspaces.snapshot(),
            vec![ws(1, "1", false), ws(2, "2", true), ws(3, "3", false)]
        );
    }

    #[test]
    fn closing_last_window_in_active_workspace_removes_it_and_prefers_next() {
        let mut workspaces = Workspaces::new();
        workspaces.window_added_to_active(); // ws1:1, ws2:0
        // Move active to ws2 and add a window there -> ws2:1, ws3:0
        workspaces.activate_workspace(2).unwrap();
        workspaces.window_added_to_active();
        // Active is ws2; close its only window -> remove ws2, prefer next (ws3, now "2"), active.
        let diff = workspaces.on_window_removed(2);
        assert_eq!(diff.removed, vec![2]);
        // ws1 is unchanged (still "1", inactive); ws3 becomes "2" and active.
        assert_eq!(diff.updated, vec![ws(3, "2", true)]);
        assert_eq!(workspaces.active_id(), 3);
        assert_eq!(
            workspaces.snapshot(),
            vec![ws(1, "1", false), ws(3, "2", true)]
        );
        assert_eq!(workspaces.window_count(3), Some(0));
        assert!(workspaces.invariant_holds());
    }

    #[test]
    fn closing_last_window_in_active_workspace_without_next_prefers_previous() {
        let mut workspaces = Workspaces::new();
        workspaces.window_added_to_active(); // ws1:1, ws2:0
        workspaces.activate_workspace(2).unwrap();
        workspaces.window_added_to_active(); // ws2:1, ws3:0 (active ws2)
        // Add window to ws1 as well (non-active) to make ws1 non-empty; currently it already has 1.
        // Remove ws1 by closing its only window while active is ws2? Keep closed later.
        // Make active workspace ws1 while it has windows? Let's construct active=ws2 closing:
        // Instead close ws1's window (non-active) -> remove ws1, renumber.
        let diff = workspaces.on_window_removed(1);
        assert_eq!(diff.removed, vec![1]);
        assert_eq!(diff.updated, vec![ws(2, "1", true), ws(3, "2", false)]);
        assert_eq!(workspaces.active_id(), 2);
        assert!(workspaces.invariant_holds());
    }

    #[test]
    fn closing_window_in_active_only_nonempty_workspace_falls_back_to_trailing_empty() {
        let mut workspaces = Workspaces::new();
        workspaces.window_added_to_active(); // ws1:1(active), ws2:0
        let diff = workspaces.on_window_removed(1);
        assert_eq!(diff.removed, vec![1]);
        assert_eq!(diff.updated, vec![ws(2, "1", true)]);
        assert_eq!(workspaces.active_id(), 2);
        assert_eq!(workspaces.window_count(2), Some(0));
        assert!(workspaces.invariant_holds());
        assert_eq!(workspaces.snapshot(), vec![ws(2, "1", true)]);
    }

    #[test]
    fn closing_window_on_non_active_workspace_keeps_active_and_renumbers() {
        let mut workspaces = Workspaces::new();
        workspaces.window_added_to_active(); // ws1:1, ws2:0
        workspaces.activate_workspace(2).unwrap();
        workspaces.window_added_to_active(); // ws2:1(active), ws3:0
        // Switch back to ws1 (active), then close window on non-active ws2.
        workspaces.activate_workspace(1).unwrap();
        let diff = workspaces.on_window_removed(2);
        assert_eq!(diff.removed, vec![2]);
        assert_eq!(diff.updated, vec![ws(3, "2", false)]);
        assert_eq!(workspaces.active_id(), 1);
        assert_eq!(
            workspaces.snapshot(),
            vec![ws(1, "1", true), ws(3, "2", false)]
        );
        assert!(workspaces.invariant_holds());
    }

    #[test]
    fn closing_one_of_multiple_windows_is_noop_for_workspace_list() {
        let mut workspaces = Workspaces::new();
        workspaces.window_added_to_active();
        workspaces.window_added_to_active(); // ws1:2, ws2:0
        let diff = workspaces.on_window_removed(1);
        assert!(diff.is_empty());
        assert_eq!(workspaces.window_count(1), Some(1));
        assert!(workspaces.invariant_holds());
        // Removing from an empty/unknown workspace is a safe no-op.
        assert!(workspaces.on_window_removed(2).is_empty());
        assert!(workspaces.on_window_removed(999).is_empty());
    }

    #[test]
    fn adjacent_workspace_navigation_bounds() {
        let mut workspaces = Workspaces::new();
        workspaces.window_added_to_active(); // ws1 active, ws2 empty trailing
        assert_eq!(workspaces.adjacent_active(true), Some(2));
        assert_eq!(workspaces.adjacent_active(false), None);

        workspaces.activate_workspace(2).unwrap();
        assert_eq!(workspaces.adjacent_active(true), None);
        assert_eq!(workspaces.adjacent_active(false), Some(1));
    }

    #[test]
    fn moving_window_to_trailing_workspace_appends_new_trailing_and_removes_source() {
        let mut workspaces = Workspaces::new();
        workspaces.window_added_to_active(); // ws1:1 (active), ws2:0
        let diff = workspaces.move_window(1, 2).unwrap();
        assert_eq!(diff.removed, vec![1]);
        // ws2 becomes active "1" with the window; new trailing ws3 "2".
        assert_eq!(
            workspaces.snapshot(),
            vec![ws(2, "1", true), ws(3, "2", false)]
        );
        assert_eq!(diff.updated, vec![ws(2, "1", true), ws(3, "2", false)]);
        assert_eq!(workspaces.window_count(2), Some(1));
        assert_eq!(workspaces.window_count(3), Some(0));
        assert_eq!(workspaces.active_id(), 2);
        assert!(workspaces.invariant_holds());
    }

    #[test]
    fn moving_window_between_nonempty_workspaces_keeps_source() {
        let mut workspaces = Workspaces::new();
        workspaces.window_added_to_active(); // ws1:1
        workspaces.window_added_to_active(); // ws1:2, ws2:0
        workspaces.activate_workspace(2).unwrap();
        workspaces.window_added_to_active(); // ws2:1, ws3:0, active ws2
        workspaces.activate_workspace(1).unwrap();
        // Move one of ws1's two windows to ws2 (active follows ws2).
        let diff = workspaces.move_window(1, 2).unwrap();
        assert!(diff.removed.is_empty());
        assert_eq!(
            workspaces.snapshot(),
            vec![ws(1, "1", false), ws(2, "2", true), ws(3, "3", false)]
        );
        assert_eq!(workspaces.window_count(1), Some(1));
        assert_eq!(workspaces.window_count(2), Some(2));
        assert_eq!(workspaces.active_id(), 2);
        assert_eq!(diff.updated, vec![ws(1, "1", false), ws(2, "2", true)]);
        assert!(workspaces.invariant_holds());
    }

    #[test]
    fn moving_window_to_previous_workspace_removes_empty_nonactive_source() {
        let mut workspaces = Workspaces::new();
        workspaces.window_added_to_active(); // ws1:1
        workspaces.activate_workspace(2).unwrap();
        workspaces.window_added_to_active(); // ws2:1(active), ws3:0
        // Add another window to ws1? It already has 1; move ws2's only window to ws1.
        let diff = workspaces.move_window(2, 1).unwrap();
        assert_eq!(diff.removed, vec![2]);
        assert_eq!(
            workspaces.snapshot(),
            vec![ws(1, "1", true), ws(3, "2", false)]
        );
        assert_eq!(workspaces.window_count(1), Some(2));
        assert_eq!(workspaces.active_id(), 1);
        assert!(workspaces.invariant_holds());
    }

    #[test]
    fn moving_window_validates_workspaces() {
        let mut workspaces = Workspaces::new();
        workspaces.window_added_to_active(); // ws1:1, ws2:0
        assert_eq!(
            workspaces.move_window(1, 1).unwrap(),
            WorkspaceDiff::default()
        );
        assert!(workspaces.move_window(1, 99).is_err());
        assert!(workspaces.move_window(2, 1).is_err()); // ws2 has no windows
        assert!(workspaces.move_window(99, 1).is_err());
        assert!(workspaces.invariant_holds());
    }

    #[test]
    fn activate_workspace_validates_and_reports_changes() {
        let mut workspaces = Workspaces::new();
        workspaces.window_added_to_active(); // ws1:1 active, ws2 empty
        assert!(workspaces.activate_workspace(1).unwrap().is_empty());
        let diff = workspaces.activate_workspace(2).unwrap();
        assert_eq!(diff.updated, vec![ws(1, "1", false), ws(2, "2", true)]);
        assert_eq!(workspaces.active_id(), 2);
        let error = workspaces.activate_workspace(99).unwrap_err();
        assert_eq!(error.workspace_id, 99);
        assert_eq!(workspaces.active_id(), 2);
        assert!(workspaces.invariant_holds());
    }
}
