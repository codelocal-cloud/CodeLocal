// Beta account-owned provider metadata and encrypted credentials.
fn provider_from_row(
    row: &tokio_postgres::Row,
) -> Result<crate::ai_providers::Provider, StoreError> {
    let raw: String = row.get(1);
    let settings: crate::ai_providers::Settings =
        serde_json::from_str(&raw).map_err(|_| unavailable("invalid stored provider metadata"))?;
    if !settings.valid() {
        return Err(unavailable("invalid stored provider settings"));
    }
    Ok(crate::ai_providers::Provider {
        id: row.get(0),
        settings,
        has_credential: true,
        last_test_status: row.get(2),
        last_test_message: row.get(3),
    })
}
pub(crate) struct ProviderProbeSnapshot {
    pub provider: crate::ai_providers::Provider,
    pub sealed: crate::ai_providers::Sealed,
    pub revision: i64,
}
impl AuthStore {
    pub(crate) async fn ai_provider_probe_snapshot(
        &self,
        user: &str,
        id: &str,
    ) -> Result<Option<ProviderProbeSnapshot>, StoreError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|_| unavailable("provider database unavailable"))?;
        let row=client.query_opt("SELECT id,settings::text,last_test_status,last_test_message,nonce,ciphertext,key_id,updated_at FROM codelocal_beta_ai_providers WHERE user_id=$1 AND id=$2",&[&user,&id]).await.map_err(|_|unavailable("provider probe unavailable"))?;
        row.map(|r| {
            Ok(ProviderProbeSnapshot {
                provider: provider_from_row(&r)?,
                sealed: crate::ai_providers::Sealed {
                    nonce: r.get(4),
                    ciphertext: r.get(5),
                    key_id: r.get(6),
                },
                revision: r.get(7),
            })
        })
        .transpose()
    }
    pub(crate) async fn record_ai_provider_probe(
        &self,
        user: &str,
        id: &str,
        revision: i64,
        status: &str,
        message: &str,
    ) -> Result<bool, StoreError> {
        if !matches!(status, "ok" | "error") || message.len() > 256 {
            return Err(unavailable("invalid provider probe result"));
        }
        let client = self
            .pool
            .get()
            .await
            .map_err(|_| unavailable("provider database unavailable"))?;
        let n=client.execute("UPDATE codelocal_beta_ai_providers SET last_test_status=$4,last_test_message=$5,updated_at=GREATEST(updated_at+1,$6) WHERE user_id=$1 AND id=$2 AND updated_at=$3",&[&user,&id,&revision,&status,&message,&now_millis()]).await.map_err(|_|unavailable("provider probe result unavailable"))?;
        Ok(n == 1)
    }
    pub(crate) async fn list_ai_providers(
        &self,
        user: &str,
    ) -> Result<Vec<crate::ai_providers::Provider>, StoreError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|_| unavailable("provider database unavailable"))?;
        let rows=client.query("SELECT id,settings::text,last_test_status,last_test_message FROM codelocal_beta_ai_providers WHERE user_id=$1 ORDER BY created_at,id LIMIT 17",&[&user]).await.map_err(|_|unavailable("provider list unavailable"))?;
        if rows.len() > crate::ai_providers::MAX_PROVIDERS as usize {
            return Err(unavailable("provider quota exceeded"));
        }
        rows.iter().map(provider_from_row).collect()
    }
    pub(crate) async fn save_ai_provider(
        &self,
        user: &str,
        id: Option<&str>,
        input: &crate::ai_providers::Mutation,
        key: &crate::ai_providers::ProviderKey,
    ) -> Result<Result<Option<crate::ai_providers::Provider>, &'static str>, StoreError> {
        let mut client = self
            .pool
            .get()
            .await
            .map_err(|_| unavailable("provider database unavailable"))?;
        let tx = client
            .transaction()
            .await
            .map_err(|_| unavailable("provider transaction unavailable"))?;
        if tx
            .query_opt(
                "SELECT id FROM codelocal_users WHERE id=$1 FOR NO KEY UPDATE",
                &[&user],
            )
            .await
            .map_err(|_| unavailable("provider account lock unavailable"))?
            .is_none()
        {
            return Ok(Ok(None));
        }
        let old = if let Some(id) = id {
            match tx.query_opt("SELECT id,settings::text,last_test_status,last_test_message FROM codelocal_beta_ai_providers WHERE user_id=$1 AND id=$2 FOR UPDATE",&[&user,&id]).await.map_err(|_|unavailable("provider unavailable"))?{
                Some(row)=>Some(provider_from_row(&row)?),None=>return Ok(Ok(None))
            }
        } else {
            None
        };
        let settings = match input.settings(old.as_ref().map(|p| &p.settings)) {
            Ok(s) => s,
            Err(e) => return Ok(Err(e)),
        };
        let credential = match input.credential() {
            Ok(k) => k,
            Err(e) => return Ok(Err(e)),
        };
        if credential.is_none()
            && old.as_ref().is_none_or(|o| {
                o.settings.base_url != settings.base_url || o.settings.protocol != settings.protocol
            })
        {
            return Ok(Err(
                "API key required for new provider or changed endpoint/protocol.",
            ));
        }
        let provider_id = if let Some(id) = id {
            id.to_owned()
        } else {
            let count: i64 = tx
                .query_one(
                    "SELECT COUNT(*) FROM codelocal_beta_ai_providers WHERE user_id=$1",
                    &[&user],
                )
                .await
                .map_err(|_| unavailable("provider quota unavailable"))?
                .get(0);
            if count >= crate::ai_providers::MAX_PROVIDERS {
                return Ok(Err("Provider limit reached."));
            }
            let mut bytes = [0u8; 16];
            getrandom::fill(&mut bytes).map_err(|_| unavailable("provider ID unavailable"))?;
            hex::encode(bytes)
        };
        let serialized = serde_json::to_string(&settings)
            .map_err(|_| unavailable("provider settings encoding failed"))?;
        let now = now_millis();
        if let Some(value) = credential {
            let sealed = key
                .seal(user, &provider_id, &settings, value)
                .map_err(|_| unavailable("provider encryption failed"))?;
            tx.execute("INSERT INTO codelocal_beta_ai_providers(user_id,id,settings,nonce,ciphertext,key_id,created_at,updated_at) VALUES($1,$2,($3::text)::jsonb,$4,$5,$6,$7,$7) ON CONFLICT(user_id,id) DO UPDATE SET settings=EXCLUDED.settings,nonce=EXCLUDED.nonce,ciphertext=EXCLUDED.ciphertext,key_id=EXCLUDED.key_id,last_test_status='',last_test_message='',updated_at=GREATEST(codelocal_beta_ai_providers.updated_at+1,EXCLUDED.updated_at)",
                &[&user,&provider_id,&serialized,&sealed.nonce,&sealed.ciphertext,&sealed.key_id,&now]).await.map_err(|_|unavailable("provider save failed"))?;
        } else {
            tx.execute("UPDATE codelocal_beta_ai_providers SET settings=($3::text)::jsonb,last_test_status='',last_test_message='',updated_at=GREATEST(updated_at+1,$4) WHERE user_id=$1 AND id=$2",&[&user,&provider_id,&serialized,&now]).await.map_err(|_|unavailable("provider update failed"))?;
        }
        tx.commit()
            .await
            .map_err(|_| unavailable("provider commit failed"))?;
        Ok(Ok(Some(crate::ai_providers::Provider {
            id: provider_id,
            settings,
            has_credential: true,
            last_test_status: String::new(),
            last_test_message: String::new(),
        })))
    }
    pub(crate) async fn delete_ai_provider(
        &self,
        user: &str,
        id: &str,
    ) -> Result<bool, StoreError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|_| unavailable("provider database unavailable"))?;
        let n = client
            .execute(
                "DELETE FROM codelocal_beta_ai_providers WHERE user_id=$1 AND id=$2",
                &[&user, &id],
            )
            .await
            .map_err(|_| unavailable("provider deletion failed"))?;
        Ok(n == 1)
    }
}
