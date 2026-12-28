use super::*;
use styr_core::event::{PermissionOption, ToolInfo};
use styr_core::ids::RequestId;
use styr_core::ipc::{WorkspaceInfo, WorkspacePersonInfo};
use styr_core::team::{ApprovalLevel, WorkspaceApprovalRule};

impl Store {
    pub(crate) fn add_workspace(&self, id: &str, name: &str, path: &Path, now: i64) -> Result<()> {
        let path = path
            .to_str()
            .context("workspace path must be valid UTF-8")?;
        self.conn.execute(
            "INSERT INTO workspaces (id, name, path, created_ms) VALUES (?1, ?2, ?3, ?4)",
            params![id, name, path, now],
        )?;
        Ok(())
    }

    pub(crate) fn remove_workspace(&self, id: &str) -> Result<bool> {
        Ok(self
            .conn
            .execute("DELETE FROM workspaces WHERE id = ?1", [id])?
            != 0)
    }

    pub(crate) fn set_workspace_person(
        &self,
        workspace: &str,
        person: &str,
        approver: bool,
        remove: bool,
    ) -> Result<bool> {
        let changed = if remove {
            self.conn.execute(
                "DELETE FROM workspace_people WHERE workspace_id = ?1 AND person_id = ?2",
                params![workspace, person],
            )?
        } else {
            self.conn.execute(
                "INSERT INTO workspace_people (workspace_id, person_id, approver) VALUES (?1, ?2, ?3)
                 ON CONFLICT(workspace_id, person_id) DO UPDATE SET approver = excluded.approver
                 WHERE approver != excluded.approver",
                params![workspace, person, approver],
            )?
        };
        Ok(changed != 0)
    }

    pub(crate) fn set_workspace_allow(
        &self,
        workspace: &str,
        prefix: &str,
        remove: bool,
    ) -> Result<bool> {
        let changed = if remove {
            self.conn.execute(
                "DELETE FROM workspace_allow WHERE workspace_id = ?1 AND prefix = ?2",
                params![workspace, prefix],
            )?
        } else {
            self.conn.execute(
                "INSERT OR IGNORE INTO workspace_allow (workspace_id, prefix) VALUES (?1, ?2)",
                params![workspace, prefix],
            )?
        };
        Ok(changed != 0)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn add_workspace_rule(
        &self,
        id: &str,
        workspace: &str,
        tool_kind: &str,
        prefix: Option<&str>,
        level: ApprovalLevel,
        allow_shell_chaining: bool,
        added_by: Option<&str>,
        now: i64,
    ) -> Result<WorkspaceApprovalRule> {
        self.conn.execute(
            "INSERT INTO workspace_rules
             (id, workspace_id, tool_kind, prefix, level, allow_shell_chaining, added_by, added_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                id,
                workspace,
                tool_kind,
                prefix,
                level.as_str(),
                allow_shell_chaining,
                added_by,
                now
            ],
        )?;
        Ok(WorkspaceApprovalRule {
            id: id.into(),
            tool_kind: tool_kind.into(),
            prefix: prefix.map(str::to_owned),
            level,
            allow_shell_chaining,
            added_by: added_by.map(str::to_owned),
            added_ms: now,
        })
    }

    pub(crate) fn remove_workspace_rule(&self, workspace: &str, rule_id: &str) -> Result<bool> {
        Ok(self.conn.execute(
            "DELETE FROM workspace_rules WHERE workspace_id = ?1 AND id = ?2",
            params![workspace, rule_id],
        )? != 0)
    }

    pub(crate) fn workspace_rules(&self, workspace: &str) -> Result<Vec<WorkspaceApprovalRule>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, tool_kind, prefix, level, allow_shell_chaining, added_by, added_ms
             FROM workspace_rules WHERE workspace_id = ?1 ORDER BY added_ms, rowid",
        )?;
        let rows = stmt.query_map([workspace], |r| {
            let level_str: String = r.get(3)?;
            let level = level_str
                .parse::<ApprovalLevel>()
                .unwrap_or(ApprovalLevel::Approver);
            Ok(WorkspaceApprovalRule {
                id: r.get(0)?,
                tool_kind: r.get(1)?,
                prefix: r.get(2)?,
                level,
                allow_shell_chaining: r.get(4)?,
                added_by: r.get(5)?,
                added_ms: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub(crate) fn workspaces(&self) -> Result<Vec<WorkspaceInfo>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, name, path, created_ms FROM workspaces ORDER BY name, path")?;
        let mut workspaces = stmt
            .query_map([], |r| {
                Ok(WorkspaceInfo {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    path: PathBuf::from(r.get::<_, String>(2)?),
                    created_ms: r.get(3)?,
                    people: vec![],
                    allow: vec![],
                    rules: vec![],
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut people = self.conn.prepare(
            "SELECT p.id, p.name, p.role, wp.approver FROM workspace_people wp
             JOIN people p ON p.id = wp.person_id WHERE wp.workspace_id = ?1 AND p.removed = 0
             ORDER BY p.name, p.id",
        )?;
        let mut allow = self.conn.prepare(
            "SELECT prefix FROM workspace_allow WHERE workspace_id = ?1 ORDER BY prefix",
        )?;
        for workspace in &mut workspaces {
            workspace.people = people
                .query_map([&workspace.id], |r| {
                    Ok(WorkspacePersonInfo {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        role: r.get(2)?,
                        approver: r.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?;
            workspace.allow = allow
                .query_map([&workspace.id], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            workspace.rules = self.workspace_rules(&workspace.id)?;
        }
        Ok(workspaces)
    }

    /// The caller resolves the folder before matching. Path components prevent sibling-prefix matches.
    pub(crate) fn workspace_for_path(&self, path: &Path) -> Result<Option<WorkspaceInfo>> {
        Ok(self
            .workspaces()?
            .into_iter()
            .filter(|workspace| path_within(path, &workspace.path))
            .max_by_key(|workspace| workspace.path.components().count()))
    }

    pub(crate) fn permission_request(
        &self,
        session: &SessionId,
        request: &RequestId,
    ) -> Result<Option<(ToolInfo, Vec<PermissionOption>)>> {
        let Some((_, _, body)) = self.permission_row(session, request)? else {
            return Ok(None);
        };
        let EventKind::PermissionRequested { tool, options, .. } = serde_json::from_str(&body)?
        else {
            bail!("invalid permission request event");
        };
        Ok(Some((tool, options)))
    }

    pub(crate) fn permission_seq(
        &self,
        session: &SessionId,
        request: &RequestId,
    ) -> Result<Option<u64>> {
        Ok(self
            .permission_row(session, request)?
            .map(|(seq, _, _)| seq as u64))
    }

    pub(crate) fn permissions_closed_after(
        &self,
        session: &SessionId,
        seq: u64,
    ) -> Result<Vec<RequestId>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT json_extract(body, '$.request') FROM events
             WHERE session_id = ?1 AND seq > ?2 AND kind = 'permission_resolved'",
        )?;
        let rows = stmt.query_map(params![session.as_str(), seq as i64], |row| {
            Ok(RequestId::from(row.get::<_, String>(0)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn permission_row(
        &self,
        session: &SessionId,
        request: &RequestId,
    ) -> Result<Option<(i64, i64, String)>> {
        Ok(self.conn.query_row(
            "SELECT seq, at_ms, body FROM events WHERE session_id = ?1 AND kind = 'permission_requested'
             AND (CASE WHEN json_valid(body) THEN json_extract(body, '$.request') END) = ?2
             ORDER BY seq DESC LIMIT 1",
            params![session.as_str(), request.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use styr_core::event::{ToolInfo, ToolKind};

    #[test]
    fn workspace_longest_component_prefix_and_membership_lifecycle() {
        let mut store = Store::open_in_memory().unwrap();
        store.add_person("p", "Pat", Role::Approver, 1).unwrap();
        store
            .add_workspace("parent", "Parent", Path::new("/work"), 1)
            .unwrap();
        store
            .add_workspace("child", "Child", Path::new("/work/nested"), 2)
            .unwrap();
        assert!(
            store
                .add_workspace("duplicate", "Duplicate", Path::new("/work"), 3)
                .is_err()
        );
        assert!(
            store
                .set_workspace_person("child", "p", true, false)
                .unwrap()
        );
        assert!(
            store
                .set_workspace_allow("child", "git status", false)
                .unwrap()
        );
        assert!(
            !store
                .set_workspace_allow("child", "git status", false)
                .unwrap()
        );
        let child = store
            .workspace_for_path(Path::new("/work/nested/repo"))
            .unwrap()
            .unwrap();
        assert_eq!(child.id, "child");
        assert!(child.people[0].approver);
        assert_eq!(child.allow, ["git status"]);
        assert_eq!(
            store
                .workspace_for_path(Path::new("/work/nested-other"))
                .unwrap()
                .unwrap()
                .id,
            "parent"
        );
        assert!(
            store
                .workspace_for_path(Path::new("/workspace"))
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .set_workspace_allow("child", "git status", true)
                .unwrap()
        );
        assert!(
            store
                .set_workspace_person("child", "p", false, true)
                .unwrap()
        );
        assert!(store.remove_workspace("child").unwrap());
        assert_eq!(
            store
                .workspace_for_path(Path::new("/work/nested"))
                .unwrap()
                .unwrap()
                .id,
            "parent"
        );
        assert!(
            store
                .conn
                .pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
                .unwrap()
                >= 12
        );
    }

    #[test]
    fn workspace_rules_crud_and_cascade_on_workspace_delete() {
        let store = Store::open_in_memory().unwrap();
        store
            .add_workspace("ws1", "Harbor", Path::new("/work/harbor"), 1)
            .unwrap();
        let r1 = store
            .add_workspace_rule(
                "r1",
                "ws1",
                "execute",
                Some("cargo test"),
                ApprovalLevel::AutoAllow,
                false,
                Some("Alice"),
                100,
            )
            .unwrap();
        assert_eq!(r1.level, ApprovalLevel::AutoAllow);
        let list = store.workspace_rules("ws1").unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].prefix.as_deref(), Some("cargo test"));
        assert_eq!(list[0].added_by.as_deref(), Some("Alice"));

        let ws = store
            .workspace_for_path(Path::new("/work/harbor/src"))
            .unwrap()
            .unwrap();
        assert_eq!(ws.rules.len(), 1);

        assert!(store.remove_workspace_rule("ws1", "r1").unwrap());
        assert!(!store.remove_workspace_rule("ws1", "r1").unwrap());
        assert!(store.workspace_rules("ws1").unwrap().is_empty());

        store
            .add_workspace_rule(
                "r2",
                "ws1",
                "edit",
                None,
                ApprovalLevel::Approver,
                false,
                None,
                200,
            )
            .unwrap();
        assert!(store.remove_workspace("ws1").unwrap());
        assert!(store.workspace_rules("ws1").unwrap().is_empty());
    }

    #[test]
    fn permission_request_is_specific_to_session_and_id() {
        let mut store = Store::open_in_memory().unwrap();
        let create = |store: &mut Store, id| {
            let update = SessionUpdate::for_native(NativeSessionRef::new(AgentKind::Claude, id));
            store.upsert_session(&update, 1).unwrap().0.id
        };
        let session = create(&mut store, "one");
        let other = create(&mut store, "two");
        let request = RequestId::from("approval");
        let tool = ToolInfo {
            name: "Bash".into(),
            kind: ToolKind::Execute,
            title: "Run".into(),
            input: serde_json::json!({"command": "git status"}),
            locations: vec![],
        };
        store
            .append(
                &session,
                EventSource::Hook,
                EventKind::PermissionRequested {
                    request: request.clone(),
                    call: None,
                    tool: tool.clone(),
                    reason: None,
                    options: vec![],
                    expires_at_ms: None,
                    decided_by: None,
                    new_command_tokens: None,
                },
                2,
            )
            .unwrap();
        assert_eq!(
            store.permission_request(&session, &request).unwrap(),
            Some((tool, vec![]))
        );
        assert!(
            store
                .permission_request(&other, &request)
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .permission_request(&session, &RequestId::from("missing"))
                .unwrap()
                .is_none()
        );
    }
}

/// Whether `path` is `base` or inside it, ignoring case on case-insensitive volumes.
pub(crate) fn path_within(path: &Path, base: &Path) -> bool {
    if path.starts_with(base) {
        return true;
    }
    if !case_insensitive(base) {
        return false;
    }
    let lower = |p: &Path| -> Vec<String> {
        p.components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect()
    };
    let (path, base) = (lower(path), lower(base));
    path.len() >= base.len() && path[..base.len()] == base[..]
}

/// Whether the volume holding `path` (or its nearest existing ancestor) ignores case.
#[cfg(target_os = "macos")]
pub(crate) fn case_insensitive(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    const PC_CASE_SENSITIVE: libc::c_int = 11;
    let Some(existing) = path.ancestors().find(|a| a.exists()) else {
        return true;
    };
    let Ok(c_path) = std::ffi::CString::new(existing.as_os_str().as_bytes()) else {
        return true;
    };
    // SAFETY: c_path is a valid NUL-terminated string for the call.
    unsafe { libc::pathconf(c_path.as_ptr(), PC_CASE_SENSITIVE) == 0 }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn case_insensitive(_path: &Path) -> bool {
    false
}
