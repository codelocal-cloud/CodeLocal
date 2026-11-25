// Owner/session-scoped decision store. No execution operation.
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
    }
}
impl AuthStore {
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
        let n=approval_db(tx.execute("INSERT INTO codelocal_beta_tool_approvals(user_id,id,session_binding,request_id,proposal,digest,model,endpoint_binding,target_binding,state,created_at,expires_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,'pending',$10,$11) ON CONFLICT DO NOTHING",&[&user,&t.id,&t.session,&t.request,&t.proposal,&t.digest,&t.model,&t.endpoint,&t.target,&t.created,&t.expires]).await)?;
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
        let r=approval_db(c.query_opt("SELECT id,session_binding,request_id,proposal,digest,model,endpoint_binding,target_binding,state,created_at,expires_at FROM codelocal_beta_tool_approvals WHERE user_id=$1 AND session_binding=$2 AND id=$3",&[&user,&session,&id]).await)?.ok_or(ApprovalFailure::Missing)?;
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
        let r=approval_db(c.query_opt("UPDATE codelocal_beta_tool_approvals SET state=$6 WHERE user_id=$1 AND session_binding=$2 AND id=$3 AND digest=$4 AND state=$5 AND expires_at>$7 RETURNING id,session_binding,request_id,proposal,digest,model,endpoint_binding,target_binding,state,created_at,expires_at",&[&user,&session,&t.id,&t.digest,&t.state,&next,&now_millis()]).await)?.ok_or(ApprovalFailure::Conflict)?;
        Ok(approval_row(&r))
    }
}
