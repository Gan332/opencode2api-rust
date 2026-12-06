//! Console OAuth credential refresh for the runtime controller.

use super::*;
use crate::oauth::{Connection, Credential, OAuthError, Plan};
use anyhow::anyhow;

impl RuntimeController {
    pub async fn resolve_oauth(&self, plan: Plan) -> Result<Connection> {
        for _ in 0..4 {
            let current = self.oauth_connection(plan)?;
            let remaining = current.credential.expires_at - OffsetDateTime::now_utc();
            if remaining >= time::Duration::minutes(5) {
                return Ok(current);
            }
            let _guard = self.oauth_refresh_lock.lock().await;
            let current = self.oauth_connection(plan)?;
            let remaining = current.credential.expires_at - OffsetDateTime::now_utc();
            if remaining >= time::Duration::minutes(5) {
                return Ok(current);
            }
            let client = crate::oauth::Client::new(None);
            let refreshed = tokio::time::timeout(
                Duration::from_secs(20),
                client.refresh(&current.credential),
            )
            .await;
            match refreshed {
                Ok(Ok(credential)) => {
                    let needs_login =
                        credential.organization_id != current.credential.organization_id;
                    self.save_oauth_credential(&current, credential, needs_login, plan)
                        .await?;
                    if needs_login {
                        return Err(crate::oauth::connection_error("invalid_grant"));
                    }
                }
                Ok(Err(error)) => {
                    if let Some(oauth_error) = error.downcast_ref::<OAuthError>() {
                        if matches!(
                            oauth_error.code.as_str(),
                            "invalid_grant"
                                | "expired_token"
                                | "unauthorized"
                                | "access_denied"
                                | "sso_required"
                        ) {
                            let _ = self
                                .save_oauth_credential(
                                    &current,
                                    current.credential.clone(),
                                    true,
                                    plan,
                                )
                                .await;
                        }
                    } else {
                        return Err(anyhow!("Console authorization could not be refreshed"));
                    }
                    return Err(error);
                }
                Err(_) => {
                    return Err(anyhow!("Console authorization could not be refreshed"))
                }
            }
        }
        Err(anyhow!(
            "Console authorization could not be refreshed; retry shortly"
        ))
    }

    pub async fn invalidate_oauth(&self, credential: &Credential, plan: Plan) {
        let target = credential.clone();
        let _ = self
            .update(|cfg| {
                let connection = match plan {
                    Plan::Go => cfg.go_oauth.as_mut(),
                    Plan::Zen => cfg.zen_oauth.as_mut(),
                };
                let Some(connection) = connection else {
                    return Err(anyhow!("Console plan is not connected"));
                };
                if connection.credential != target || connection.needs_login {
                    return Err(anyhow!("Console authorization is no longer current"));
                }
                connection.needs_login = true;
                Ok(())
            })
            .await;
    }

    fn oauth_connection(&self, plan: Plan) -> Result<Connection> {
        let cfg = self.cfg.read();
        let connection = match plan {
            Plan::Go => cfg.go_oauth.clone(),
            Plan::Zen => cfg.zen_oauth.clone(),
        };
        let Some(connection) = connection else {
            return Err(anyhow!("Console plan is not connected"));
        };
        if connection.needs_login {
            return Err(crate::oauth::connection_error("invalid_grant"));
        }
        connection.validate_for_plan(plan)?;
        if !(OffsetDateTime::now_utc() < connection.credential.expires_at) {
            return Err(crate::oauth::connection_error("expired_token"));
        }
        Ok(connection)
    }

    async fn save_oauth_credential(
        &self,
        previous: &Connection,
        credential: Credential,
        needs_login: bool,
        plan: Plan,
    ) -> Result<()> {
        let mut changed = false;
        let previous_credential = previous.credential.clone();
        let previous_login = previous.needs_login;
        let saved = credential.clone();
        let result = self
            .update(|cfg| {
                let connection = match plan {
                    Plan::Go => cfg.go_oauth.as_mut(),
                    Plan::Zen => cfg.zen_oauth.as_mut(),
                };
                let Some(connection) = connection else {
                    changed = true;
                    return Err(anyhow!("Console plan connection changed"));
                };
                if connection.credential != previous_credential
                    || connection.needs_login != previous_login
                {
                    changed = true;
                    return Err(anyhow!("Console plan connection changed"));
                }
                connection.credential = saved.clone();
                connection.needs_login = needs_login;
                Ok(())
            })
            .await;
        if changed {
            return Err(anyhow!(
                "Console plan connection changed; retry with the current configuration"
            ));
        }
        result.map_err(|_| {
            anyhow!("Console authorization could not be saved safely; sign in again")
        })?;
        Ok(())
    }
}
