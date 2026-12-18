use super::*;
use crate::idp::Identity;
use styr_core::team::{AdminRequest, AdminStatus, ClaimKind, SignInConfig};

pub(crate) struct DeviceIdentity {
    pub person: String,
    pub provider: String,
    pub subject: String,
    pub generation: i64,
}

impl Store {
    pub(crate) fn atomic_team<T>(
        &mut self,
        work: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        match work(self) {
            Ok(value) => {
                if let Err(error) = self.conn.execute_batch("COMMIT") {
                    let _ = self.conn.execute_batch("ROLLBACK");
                    return Err(error.into());
                }
                Ok(value)
            }
            Err(error) => {
                self.conn.execute_batch("ROLLBACK")?;
                Err(error)
            }
        }
    }

    pub(crate) fn signin_config(&self) -> Result<SignInConfig> {
        Ok(self
            .meta("team_signin")?
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?
            .unwrap_or_default())
    }

    pub(crate) fn set_signin_config(&mut self, config: &SignInConfig) -> Result<()> {
        self.set_meta("team_signin", &serde_json::to_string(config)?)
    }

    pub(crate) fn set_person_email(&self, person: &str, email: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE people SET email = ?2 WHERE id = ?1",
            params![person, email],
        )?;
        Ok(())
    }

    pub(crate) fn person_email(&self, person: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT email FROM people WHERE id = ?1", [person], |r| {
                r.get(0)
            })?)
    }

    pub(crate) fn identity_person(&self, identity: &Identity) -> Result<Option<String>> {
        Ok(self.conn.query_row(
            "SELECT id FROM people WHERE removed = 0 AND idp_provider = ?1 AND idp_subject = ?2",
            params![identity.provider.as_str(), identity.subject], |r| r.get(0),
        ).optional()?)
    }

    pub(crate) fn bind_identity(&self, email: &str, identity: &Identity) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "UPDATE people SET idp_provider = ?2, idp_subject = ?3
             WHERE email = ?1 AND removed = 0 AND idp_subject IS NULL RETURNING id",
                params![email, identity.provider.as_str(), identity.subject],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub(crate) fn prebind_person(&self, person: &str, provider: &str, subject: &str) -> Result<()> {
        anyhow::ensure!(
            self.conn.execute(
                "UPDATE people SET idp_provider = ?2, idp_subject = ?3
             WHERE id = ?1 AND removed = 0 AND idp_subject IS NULL",
                params![person, provider, subject],
            )? == 1,
            "person already has a sign-in identity"
        );
        Ok(())
    }

    pub(crate) fn device_identity(&self, device: &str) -> Result<Option<DeviceIdentity>> {
        Ok(self
            .conn
            .query_row(
                "SELECT p.id, p.idp_provider, p.idp_subject, d.reauth_generation
             FROM devices d JOIN people p ON p.id = d.person_id
             WHERE d.id = ?1 AND d.revoked = 0 AND p.removed = 0 AND p.idp_subject IS NOT NULL",
                [device],
                |r| {
                    Ok(DeviceIdentity {
                        person: r.get(0)?,
                        provider: r.get(1)?,
                        subject: r.get(2)?,
                        generation: r.get(3)?,
                    })
                },
            )
            .optional()?)
    }

    pub(crate) fn mark_device_verified(&self, device: &str) -> Result<()> {
        anyhow::ensure!(self.conn.execute(
            "UPDATE devices SET signin_enrolled = 1, reauth_required = 0 WHERE id = ?1 AND revoked = 0",
            [device],
        )? == 1, "inactive device");
        Ok(())
    }

    pub(crate) fn rotate_team_token(&self, device: &str, secret_hash: &[u8]) -> Result<()> {
        anyhow::ensure!(
            self.conn.execute(
                "UPDATE devices SET secret_hash = ?2, signin_enrolled = 1, reauth_required = 0,
             reauth_generation = reauth_generation + 1 WHERE id = ?1 AND revoked = 0",
                params![device, secret_hash],
            )? == 1,
            "inactive device"
        );
        Ok(())
    }

    pub(crate) fn reauth_required(&self, device: &str) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT reauth_required FROM devices WHERE id = ?1 AND revoked = 0",
                [device],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    pub(crate) fn insert_admin(&self, request: &AdminRequest) -> Result<()> {
        self.conn.execute(
            "INSERT INTO admin_requests (id, change_json, status, requested_by, requested_device, created_ms)
             VALUES (?1, ?2, 'pending', ?3, ?4, ?5)",
            params![request.id, serde_json::to_string(&request.change)?, request.requested_by,
                    request.requested_device, request.created_ms],
        )?;
        Ok(())
    }

    pub(crate) fn pending_admin(&self, id: Option<&str>) -> Result<Vec<AdminRequest>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, change_json, requested_by, requested_device, created_ms FROM admin_requests
             WHERE status = 'pending' AND created_ms > ?2 AND (?1 IS NULL OR id = ?1)
             ORDER BY created_ms, id",
        )?;
        let fresh_after = styr_core::event::now_ms() - crate::daemon::team::ADMIN_REQUEST_TTL_MS;
        let mut rows = stmt.query(params![id, fresh_after])?;
        let mut requests = Vec::new();
        while let Some(row) = rows.next()? {
            requests.push(AdminRequest {
                id: row.get(0)?,
                change: serde_json::from_str(&row.get::<_, String>(1)?)?,
                status: AdminStatus::Pending,
                requested_by: row.get(2)?,
                requested_device: row.get(3)?,
                created_ms: row.get(4)?,
                decided_by: None,
                decided_ms: None,
            });
        }
        Ok(requests)
    }

    /// Mark pending requests created at or before `created_before` (all with
    /// `None`) expired and release their claims. Returns their ids.
    pub(crate) fn expire_admin(
        &self,
        created_before: Option<i64>,
        now: i64,
    ) -> Result<Vec<String>> {
        let ids: Vec<String> = self
            .conn
            .prepare(
                "UPDATE admin_requests SET status = 'expired', decided_ms = ?2
                 WHERE status = 'pending' AND (?1 IS NULL OR created_ms <= ?1) RETURNING id",
            )?
            .query_map(params![created_before, now], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for id in &ids {
            self.clear_claim(ClaimKind::AdminRequest, id)?;
        }
        Ok(ids)
    }

    pub(crate) fn decide_admin(
        &self,
        id: &str,
        approved: bool,
        person: &str,
        now: i64,
    ) -> Result<()> {
        let state = if approved { "approved" } else { "denied" };
        anyhow::ensure!(
            self.conn.execute(
                "UPDATE admin_requests SET status = ?2, decided_by = ?3, decided_ms = ?4
             WHERE id = ?1 AND status = 'pending'",
                params![id, state, person, now],
            )? == 1,
            "admin request is no longer pending"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrading_v10_preserves_existing_people_and_devices() {
        let mut store = Store::open_in_memory().unwrap();
        store
            .add_person("person", "Original", Role::Owner, 1)
            .unwrap();
        store
            .insert_device("phone", "Original phone", b"hash", 2)
            .unwrap();
        store
            .link_device_to_person("phone", Some("person"))
            .unwrap();
        store
            .conn
            .execute_batch(
                "DROP TRIGGER team_role_changed;
             DROP TRIGGER team_device_relinked;
             DROP TABLE admin_requests;
             DROP INDEX people_email;
             DROP INDEX people_identity;
             ALTER TABLE people DROP COLUMN email;
             ALTER TABLE people DROP COLUMN idp_provider;
             ALTER TABLE people DROP COLUMN idp_subject;
             ALTER TABLE devices DROP COLUMN signin_enrolled;
             ALTER TABLE devices DROP COLUMN reauth_required;
             ALTER TABLE devices DROP COLUMN reauth_generation;
             PRAGMA user_version=10;",
            )
            .unwrap();
        let store = Store::init(store.conn).unwrap();
        assert_eq!(
            store.person_for_device("phone").unwrap().unwrap().id,
            "person"
        );
        assert_eq!(store.person_email("person").unwrap(), None);
        assert!(store.device_identity("phone").unwrap().is_none());
        assert!(!store.reauth_required("phone").unwrap());
    }
}
