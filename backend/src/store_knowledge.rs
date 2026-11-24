// Included from store.rs; aggregate-only Project Brain snapshots.
#[derive(Clone,Debug,Serialize,Deserialize,PartialEq,Eq)]
#[serde(rename_all="camelCase",deny_unknown_fields)]
pub struct KnowledgeSnapshot {
    pub rust_files:i32,
    pub go_files:i32,
    pub python_files:i32,
    pub typescript_files:i32,
    pub javascript_files:i32,
    pub observations:i32,
    pub semantic_checks:i32,
    pub learned_checks:i32,
    pub scan_truncated:bool,
}

impl KnowledgeSnapshot {
    pub fn valid(&self)->bool{
        let files=self.languages().map(|(_,n)|n);
        files.iter().all(|n|(0..=512).contains(n)) && files.iter().sum::<i32>()<=512
            && (0..=512).contains(&self.observations)
            && (0..=self.observations).contains(&self.semantic_checks)
            && (0..=self.semantic_checks).contains(&self.learned_checks)
    }
    pub fn languages(&self)->[(&'static str,i32);5]{
        [("Rust",self.rust_files),("Go",self.go_files),("Python",self.python_files),
         ("TypeScript",self.typescript_files),("JavaScript",self.javascript_files)]
    }
}

#[derive(Clone,Debug)]
pub struct KnowledgeRow {
    pub device_id:String,
    pub workspace_id:String,
    pub workspace_name:String,
    pub updated_at:i64,
    pub snapshot:KnowledgeSnapshot,
}

impl AuthStore {
    pub async fn publish_knowledge(&self, device:&DeviceRecord, workspace:&str,
        snapshot:Option<&KnowledgeSnapshot>)->Result<bool,StoreError>{
        if snapshot.is_some_and(|s|!s.valid()) {return Ok(false);}
        let mut client=self.pool.get().await.map_err(|_|unavailable("knowledge storage unavailable"))?;
        let tx=client.transaction().await.map_err(|_|unavailable("knowledge transaction unavailable"))?;
        // Serialize with pairing rotation, revocation and workspace sync.
        let active=tx.query_opt("SELECT revoked_at FROM codelocal_devices WHERE credential_id=$1 AND user_id=$2 AND device_id=$3 FOR UPDATE",
            &[&device.credential_id,&device.user_id,&device.device_id]).await.map_err(|_|unavailable("knowledge device lock failed"))?;
        if active.is_none_or(|r|r.get::<_,Option<i64>>(0).is_some()){return Ok(false);}
        if let Some(s)=snapshot {
            let owned=tx.query_opt("SELECT 1 FROM codelocal_workspaces WHERE user_id=$1 AND device_id=$2 AND workspace_id=$3 AND NOT managed AND NOT system_app FOR SHARE",
                &[&device.user_id,&device.device_id,&workspace]).await.map_err(|_|unavailable("knowledge scope lookup failed"))?;
            if owned.is_none(){return Ok(false);}
            tx.execute("INSERT INTO codelocal_beta_knowledge_snapshots(user_id,device_id,workspace_id,rust_files,go_files,python_files,typescript_files,javascript_files,observations,semantic_checks,learned_checks,scan_truncated,updated_at)
                VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)
                ON CONFLICT(user_id,device_id,workspace_id) DO UPDATE SET rust_files=EXCLUDED.rust_files,go_files=EXCLUDED.go_files,python_files=EXCLUDED.python_files,typescript_files=EXCLUDED.typescript_files,javascript_files=EXCLUDED.javascript_files,observations=EXCLUDED.observations,semantic_checks=EXCLUDED.semantic_checks,learned_checks=EXCLUDED.learned_checks,scan_truncated=EXCLUDED.scan_truncated,updated_at=EXCLUDED.updated_at",
                &[&device.user_id,&device.device_id,&workspace,&s.rust_files,&s.go_files,&s.python_files,&s.typescript_files,&s.javascript_files,&s.observations,&s.semantic_checks,&s.learned_checks,&s.scan_truncated,&now_millis()])
                .await.map_err(|_|unavailable("knowledge snapshot write failed"))?;
        } else {
            tx.execute("DELETE FROM codelocal_beta_knowledge_snapshots WHERE user_id=$1 AND device_id=$2 AND workspace_id=$3",
                &[&device.user_id,&device.device_id,&workspace]).await.map_err(|_|unavailable("knowledge withdrawal failed"))?;
        }
        tx.commit().await.map_err(|_|unavailable("knowledge transaction commit failed"))?;
        Ok(true)
    }

    pub async fn knowledge_catalog(&self,user_id:&str)->Result<Vec<KnowledgeRow>,StoreError>{
        let client=self.pool.get().await.map_err(|_|unavailable("knowledge storage unavailable"))?;
        let rows=client.query("SELECT k.device_id,k.workspace_id,w.workspace_name,k.updated_at,k.rust_files,k.go_files,k.python_files,k.typescript_files,k.javascript_files,k.observations,k.semantic_checks,k.learned_checks,k.scan_truncated
            FROM codelocal_beta_knowledge_snapshots k
            JOIN codelocal_workspaces w USING(user_id,device_id,workspace_id)
            JOIN codelocal_devices d ON d.user_id=k.user_id AND d.device_id=k.device_id
            WHERE k.user_id=$1 AND d.revoked_at IS NULL AND NOT w.managed AND NOT w.system_app
            ORDER BY k.updated_at DESC,k.device_id,k.workspace_id LIMIT 1001",&[&user_id]).await.map_err(|_|unavailable("knowledge catalog unavailable"))?;
        if rows.len()>1000{return Err(unavailable("knowledge catalog limit reached"));}
        Ok(rows.into_iter().map(|r|KnowledgeRow{device_id:r.get(0),workspace_id:r.get(1),workspace_name:r.get(2),updated_at:r.get(3),
            snapshot:KnowledgeSnapshot{rust_files:r.get(4),go_files:r.get(5),python_files:r.get(6),typescript_files:r.get(7),javascript_files:r.get(8),
                observations:r.get(9),semantic_checks:r.get(10),learned_checks:r.get(11),scan_truncated:r.get(12)}}).collect())
    }
}
