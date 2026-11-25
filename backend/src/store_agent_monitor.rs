// Explicit aggregate checkpoint publication, scoped to current registered device.
impl AuthStore {
    pub(crate) async fn publish_agent_snapshot(
        &self,
        device: &DeviceRecord,
        workspace: &str,
        snapshot: Option<&crate::agent_monitor::Snapshot>,
    ) -> Result<bool, StoreError> {
        if snapshot.is_some_and(|s| !s.valid()) {
            return Ok(false);
        }
        let mut c = self
            .pool
            .get()
            .await
            .map_err(|_| unavailable("agent status storage unavailable"))?;
        let tx = c
            .transaction()
            .await
            .map_err(|_| unavailable("agent status transaction unavailable"))?;
        let active=tx.query_opt("SELECT revoked_at FROM codelocal_devices WHERE credential_id=$1 AND user_id=$2 AND device_id=$3 FOR UPDATE",&[&device.credential_id,&device.user_id,&device.device_id]).await.map_err(|_|unavailable("agent status device lookup failed"))?;
        if active.is_none_or(|r| r.get::<_, Option<i64>>(0).is_some()) {
            return Ok(false);
        }
        if let Some(s) = snapshot {
            let owned=tx.query_opt("SELECT 1 FROM codelocal_workspaces WHERE user_id=$1 AND device_id=$2 AND workspace_id=$3 AND NOT managed AND NOT system_app FOR SHARE",&[&device.user_id,&device.device_id,&workspace]).await.map_err(|_|unavailable("agent status scope lookup failed"))?;
            if owned.is_none() {
                return Ok(false);
            }
            let raw = serde_json::to_string(s)
                .map_err(|_| unavailable("agent status encoding failed"))?;
            tx.execute("INSERT INTO codelocal_beta_agent_snapshots(user_id,device_id,workspace_id,credential_id,snapshot,updated_at) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT(user_id,device_id,workspace_id) DO UPDATE SET credential_id=EXCLUDED.credential_id,snapshot=EXCLUDED.snapshot,updated_at=EXCLUDED.updated_at",&[&device.user_id,&device.device_id,&workspace,&device.credential_id,&raw,&now_millis()]).await.map_err(|_|unavailable("agent status write failed"))?;
        } else {
            tx.execute("DELETE FROM codelocal_beta_agent_snapshots WHERE user_id=$1 AND device_id=$2 AND workspace_id=$3",&[&device.user_id,&device.device_id,&workspace]).await.map_err(|_|unavailable("agent status withdrawal failed"))?;
        }
        tx.commit()
            .await
            .map_err(|_| unavailable("agent status commit failed"))?;
        Ok(true)
    }
    pub(crate) async fn agent_snapshot_catalog(
        &self,
        user: &str,
    ) -> Result<Vec<serde_json::Value>, StoreError> {
        let c = self
            .pool
            .get()
            .await
            .map_err(|_| unavailable("agent status storage unavailable"))?;
        let rows=c.query("SELECT a.device_id,a.workspace_id,w.workspace_name,a.updated_at,a.snapshot FROM codelocal_beta_agent_snapshots a JOIN codelocal_workspaces w USING(user_id,device_id,workspace_id) JOIN codelocal_devices d ON d.user_id=a.user_id AND d.device_id=a.device_id AND d.credential_id=a.credential_id WHERE a.user_id=$1 AND d.revoked_at IS NULL AND NOT w.managed AND NOT w.system_app ORDER BY a.updated_at DESC,a.device_id,a.workspace_id LIMIT 201",&[&user]).await.map_err(|_|unavailable("agent status catalog unavailable"))?;
        if rows.len() > 200 {
            return Err(unavailable("agent status catalog limit"));
        }
        rows.into_iter().map(|r|{
            let s:crate::agent_monitor::Snapshot=serde_json::from_str(&r.get::<_,String>(4)).map_err(|_|unavailable("agent status corrupt"))?;
            if !s.valid(){return Err(unavailable("agent status invalid"));}
            Ok(serde_json::json!({"deviceId":r.get::<_,String>(0),"workspaceId":r.get::<_,String>(1),"workspaceName":r.get::<_,String>(2),"publishedAt":r.get::<_,i64>(3),"snapshot":s}))
        }).collect()
    }
}
