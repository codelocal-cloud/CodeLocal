// Owner/session-scoped decisions and atomic metadata-only execution.
use crate::chat_approvals::{Failure as ApprovalFailure, QUOTA, Ticket};
fn approval_db<T, E>(r: Result<T, E>) -> Result<T, ApprovalFailure> {
    r.map_err(|_| ApprovalFailure::Storage)
}
fn approval_row(r: &tokio_postgres::Row) -> Ticket {
    Ticket {
        id: r.get(0),
        session: r.get(1),
        request: r.get(2),
        proposal: r.get(3),
        digest: r.get(4),
        model: r.get(5),
        endpoint: r.get(6),
        target: r.get(7),
        state: r.get(8),
        created: r.get(9),
        expires: r.get(10),
        execution_intent: r.get(11),
        native_context: r.get(12),
    }
}
impl AuthStore {
    /// Read-only receipt. Claim means permission was reserved, not proof that
    /// the provider received a request or returned a reply.
    pub(crate) async fn tool_receipt(
        &self,
        user: &str,
        session: &str,
        id: &str,
    ) -> Result<crate::chat_approvals::Receipt, ApprovalFailure> {
        let c = approval_db(self.pool.get().await)?;
        let r=approval_db(c.query_opt("SELECT id,session_binding,request_id,proposal,digest,model,endpoint_binding,target_binding,state,created_at,expires_at,execution_intent,native_context,result,continuation_claimed_at FROM codelocal_beta_tool_approvals WHERE user_id=$1 AND session_binding=$2 AND id=$3",&[&user,&session,&id]).await)?.ok_or(ApprovalFailure::Missing)?;
        let ticket = approval_row(&r);
        if ticket.digest != ticket.digest_for(user) {
            return Err(ApprovalFailure::Storage);
        }
        let result: Option<String> = r.get(13);
        let claimed_at: Option<i64> = r.get(14);
        if (ticket.state == "consumed") != result.is_some()
            || claimed_at.is_some() && ticket.state != "consumed"
        {
            return Err(ApprovalFailure::Storage);
        }
        Ok(crate::chat_approvals::Receipt {
            ticket,
            result,
            claimed_at,
        })
    }

    pub(crate) async fn continuation_snapshot(
        &self,
        user: &str,
        session: &str,
        id: &str,
    ) -> Result<(Ticket, String), ApprovalFailure> {
        let c = approval_db(self.pool.get().await)?;
        let r=approval_db(c.query_opt("SELECT id,session_binding,request_id,proposal,digest,model,endpoint_binding,target_binding,state,created_at,expires_at,execution_intent,native_context,result,continuation_claimed_at FROM codelocal_beta_tool_approvals WHERE user_id=$1 AND session_binding=$2 AND id=$3",&[&user,&session,&id]).await)?.ok_or(ApprovalFailure::Missing)?;
        let t = approval_row(&r);
        if t.state != "consumed"
            || !t.execution_intent
            || t.digest != t.digest_for(user)
            || t.expires <= now_millis()
            || r.get::<_, Option<i64>>(14).is_some()
        {
            return Err(ApprovalFailure::Conflict);
        }
        let result: String = r
            .get::<_, Option<String>>(13)
            .ok_or(ApprovalFailure::Storage)?;
        Ok((t, result))
    }
    pub(crate) async fn claim_continuation(
        &self,
        user: &str,
        t: &Ticket,
        result: &str,
        revision: i64,
        consent: &str,
    ) -> Result<(), ApprovalFailure> {
        if t.state != "consumed"
            || !t.execution_intent
            || t.digest != t.digest_for(user)
            || !crate::chat_approvals::digest_valid(consent)
        {
            return Err(ApprovalFailure::Conflict);
        }
        let mut c = approval_db(self.pool.get().await)?;
        let tx = approval_db(c.transaction().await)?;
        let row=approval_db(tx.query_opt("SELECT id FROM codelocal_beta_tool_approvals WHERE user_id=$1 AND session_binding=$2 AND id=$3 AND digest=$4 AND state='consumed' AND execution_intent AND result=$5 AND continuation_claimed_at IS NULL AND expires_at>$6 AND native_context IS NOT DISTINCT FROM $7 FOR UPDATE",&[&user,&t.session,&t.id,&t.digest,&result,&now_millis(),&t.native_context]).await)?.ok_or(ApprovalFailure::Conflict)?;
        let _: String = row.get(0);
        let selection =
            crate::model_router::Selection::parse(&t.model).ok_or(ApprovalFailure::Scope)?;
        let provider=approval_db(tx.query_opt("SELECT settings::text,updated_at FROM codelocal_beta_ai_providers WHERE user_id=$1 AND id=$2 FOR SHARE",&[&user,&selection.provider_id]).await)?.ok_or(ApprovalFailure::Scope)?;
        let settings: crate::ai_providers::Settings =
            serde_json::from_str(&provider.get::<_, String>(0))
                .map_err(|_| ApprovalFailure::Storage)?;
        if provider.get::<_, i64>(1) != revision
            || !settings.valid()
            || !settings.enabled
            || !settings.models.iter().any(|m| m == selection.model)
            || crate::chat_threads::binding(&settings) != t.endpoint
        {
            return Err(ApprovalFailure::Scope);
        }
        let rows=approval_db(tx.query("SELECT d.credential_id,w.device_id,d.device_name,w.workspace_id,w.workspace_name,w.managed,w.system_app,w.last_seen_at FROM codelocal_workspaces w JOIN codelocal_devices d ON d.user_id=w.user_id AND d.device_id=w.device_id WHERE w.user_id=$1 AND d.revoked_at IS NULL AND NOT w.managed AND NOT w.system_app ORDER BY w.device_id,w.workspace_id,d.credential_id LIMIT 1000 FOR SHARE OF d,w",&[&user]).await)?;
        let rows: Vec<_> = rows
            .into_iter()
            .map(|r| WorkspaceRow {
                credential_id: r.get(0),
                device_id: r.get(1),
                device_name: r.get(2),
                workspace_id: r.get(3),
                workspace_name: r.get(4),
                managed: r.get(5),
                system_app: r.get(6),
                last_seen_at: r.get(7),
            })
            .collect();
        crate::chat_native::validate_prior(user, t, &rows)?;
        if crate::chat_approvals::metadata_result(user, t, &rows)? != result {
            return Err(ApprovalFailure::Scope);
        }
        let n=approval_db(tx.execute("UPDATE codelocal_beta_tool_approvals SET continuation_claimed_at=$4,continuation_digest=$5 WHERE user_id=$1 AND session_binding=$2 AND id=$3 AND continuation_claimed_at IS NULL AND expires_at>$4",&[&user,&t.session,&t.id,&now_millis(),&consent]).await)?;
        if n != 1 {
            return Err(ApprovalFailure::Conflict);
        }
        approval_db(tx.commit().await)?;
        Ok(())
    }
    /// No external I/O: the approved metadata read, consumption and result
    /// commit together. Locks serialize competing execution/revocation.
    pub(crate) async fn execute_metadata_ticket(
        &self,
        user: &str,
        session: &str,
        id: &str,
        digest: &str,
    ) -> Result<(Ticket, serde_json::Value), ApprovalFailure> {
        let mut c = approval_db(self.pool.get().await)?;
        let tx = approval_db(c.transaction().await)?;
        let row=approval_db(tx.query_opt("SELECT id,session_binding,request_id,proposal,digest,model,endpoint_binding,target_binding,state,created_at,expires_at,execution_intent,native_context FROM codelocal_beta_tool_approvals WHERE user_id=$1 AND session_binding=$2 AND id=$3 FOR UPDATE",&[&user,&session,&id]).await)?.ok_or(ApprovalFailure::Missing)?;
        let t = approval_row(&row);
        if !t.execution_intent
            || t.state != "approved"
            || t.expires <= now_millis()
            || t.digest != digest
            || t.digest != t.digest_for(user)
        {
            return Err(ApprovalFailure::Conflict);
        }
        let selection =
            crate::model_router::Selection::parse(&t.model).ok_or(ApprovalFailure::Scope)?;
        let provider=approval_db(tx.query_opt("SELECT settings::text FROM codelocal_beta_ai_providers WHERE user_id=$1 AND id=$2 FOR SHARE",&[&user,&selection.provider_id]).await)?.ok_or(ApprovalFailure::Scope)?;
        let settings: crate::ai_providers::Settings =
            serde_json::from_str(&provider.get::<_, String>(0))
                .map_err(|_| ApprovalFailure::Storage)?;
        if !settings.valid()
            || !settings.enabled
            || !settings.models.iter().any(|m| m == selection.model)
            || crate::chat_threads::binding(&settings) != t.endpoint
        {
            return Err(ApprovalFailure::Scope);
        }
        let rows=approval_db(tx.query("SELECT d.credential_id,w.device_id,d.device_name,w.workspace_id,w.workspace_name,w.managed,w.system_app,w.last_seen_at FROM codelocal_workspaces w JOIN codelocal_devices d ON d.user_id=w.user_id AND d.device_id=w.device_id WHERE w.user_id=$1 AND d.revoked_at IS NULL AND NOT w.managed AND NOT w.system_app ORDER BY w.device_id,w.workspace_id,d.credential_id LIMIT 1000 FOR SHARE OF d,w",&[&user]).await)?;
        let rows: Vec<_> = rows
            .into_iter()
            .map(|r| WorkspaceRow {
                credential_id: r.get(0),
                device_id: r.get(1),
                device_name: r.get(2),
                workspace_id: r.get(3),
                workspace_name: r.get(4),
                managed: r.get(5),
                system_app: r.get(6),
                last_seen_at: r.get(7),
            })
            .collect();
        let result = crate::chat_approvals::metadata_result(user, &t, &rows)?;
        let value = serde_json::from_str(&result).map_err(|_| ApprovalFailure::Storage)?;
        let row=approval_db(tx.query_opt("UPDATE codelocal_beta_tool_approvals SET state='consumed',result=$5 WHERE user_id=$1 AND session_binding=$2 AND id=$3 AND digest=$4 AND state='approved' AND execution_intent AND expires_at>$6 RETURNING id,session_binding,request_id,proposal,digest,model,endpoint_binding,target_binding,state,created_at,expires_at,execution_intent,native_context",&[&user,&session,&id,&digest,&result,&now_millis()]).await)?.ok_or(ApprovalFailure::Conflict)?;
        let ticket = approval_row(&row);
        approval_db(tx.commit().await)?;
        Ok((ticket, value))
    }
    pub(crate) async fn insert_tool_ticket(
        &self,
        user: &str,
        t: &Ticket,
    ) -> Result<(), ApprovalFailure> {
        if t.state != "pending" || t.digest != t.digest_for(user) || t.expires <= now_millis() {
            return Err(ApprovalFailure::Conflict);
        }
        let mut c = approval_db(self.pool.get().await)?;
        let tx = approval_db(c.transaction().await)?;
        if approval_db(
            tx.query_opt(
                "SELECT id FROM codelocal_users WHERE id=$1 FOR UPDATE",
                &[&user],
            )
            .await,
        )?
        .is_none()
        {
            return Err(ApprovalFailure::Missing);
        }
        approval_db(
            tx.execute(
                "DELETE FROM codelocal_beta_tool_approvals WHERE user_id=$1 AND expires_at<=$2",
                &[&user, &now_millis()],
            )
            .await,
        )?;
        let count: i64 = approval_db(
            tx.query_one(
                "SELECT COUNT(*) FROM codelocal_beta_tool_approvals WHERE user_id=$1",
                &[&user],
            )
            .await,
        )?
        .get(0);
        if count >= QUOTA {
            return Err(ApprovalFailure::Limit);
        }
        let n=approval_db(tx.execute("INSERT INTO codelocal_beta_tool_approvals(user_id,id,session_binding,request_id,proposal,digest,model,endpoint_binding,target_binding,state,created_at,expires_at,execution_intent,native_context) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,'pending',$10,$11,$12,$13) ON CONFLICT DO NOTHING",&[&user,&t.id,&t.session,&t.request,&t.proposal,&t.digest,&t.model,&t.endpoint,&t.target,&t.created,&t.expires,&t.execution_intent,&t.native_context]).await)?;
        if n != 1 {
            return Err(ApprovalFailure::Conflict);
        }
        approval_db(tx.commit().await)?;
        Ok(())
    }
    pub(crate) async fn tool_ticket(
        &self,
        user: &str,
        session: &str,
        id: &str,
    ) -> Result<Ticket, ApprovalFailure> {
        let c = approval_db(self.pool.get().await)?;
        let r=approval_db(c.query_opt("SELECT id,session_binding,request_id,proposal,digest,model,endpoint_binding,target_binding,state,created_at,expires_at,execution_intent,native_context FROM codelocal_beta_tool_approvals WHERE user_id=$1 AND session_binding=$2 AND id=$3",&[&user,&session,&id]).await)?.ok_or(ApprovalFailure::Missing)?;
        Ok(approval_row(&r))
    }
    pub(crate) async fn decide_tool_ticket(
        &self,
        user: &str,
        session: &str,
        t: &Ticket,
        next: &str,
    ) -> Result<Ticket, ApprovalFailure> {
        if !matches!(
            (t.state.as_str(), next),
            ("pending", "approved" | "denied") | ("approved", "revoked")
        ) || session != t.session
            || t.digest != t.digest_for(user)
        {
            return Err(ApprovalFailure::Conflict);
        }
        let c = approval_db(self.pool.get().await)?;
        let r=approval_db(c.query_opt("UPDATE codelocal_beta_tool_approvals SET state=$6 WHERE user_id=$1 AND session_binding=$2 AND id=$3 AND digest=$4 AND state=$5 AND expires_at>$7 RETURNING id,session_binding,request_id,proposal,digest,model,endpoint_binding,target_binding,state,created_at,expires_at,execution_intent,native_context",&[&user,&session,&t.id,&t.digest,&t.state,&next,&now_millis()]).await)?.ok_or(ApprovalFailure::Conflict)?;
        Ok(approval_row(&r))
    }
}
