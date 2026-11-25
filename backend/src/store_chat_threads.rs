// Account-scoped beta conversation storage. Completed pairs only.
use crate::chat_threads::{
    LEASE_MS, MAX_THREADS, MAX_TURNS, Message as ChatMessage, ReservedTurn, Thread, ThreadError,
};
fn thread_row(r: &tokio_postgres::Row) -> Thread {
    Thread {
        id: r.get(0),
        title: r.get(1),
        model: r.get(2),
        created_at: r.get(3),
        updated_at: r.get(4),
        workspace_key: String::new(),
    }
}
fn chat_pairs(rows: Vec<tokio_postgres::Row>) -> Vec<ChatMessage> {
    rows.into_iter()
        .rev()
        .flat_map(|r| {
            [
                ChatMessage {
                    role: "user",
                    content: r.get(0),
                },
                ChatMessage {
                    role: "assistant",
                    content: r.get(1),
                },
            ]
        })
        .collect()
}
fn chat_db<T, E>(r: Result<T, E>) -> Result<T, ThreadError> {
    r.map_err(|_| ThreadError::Storage)
}
impl AuthStore {
    pub(crate) async fn chat_threads(&self, user: &str) -> Result<Vec<Thread>, ThreadError> {
        let c = chat_db(self.pool.get().await)?;
        let rows=chat_db(c.query("SELECT id,title,model,created_at,updated_at FROM codelocal_beta_chat_threads WHERE user_id=$1 ORDER BY updated_at DESC,id LIMIT 100",&[&user]).await)?;
        Ok(rows.iter().map(thread_row).collect())
    }
    pub(crate) async fn create_chat_thread(
        &self,
        user: &str,
        model: &str,
        binding: &str,
    ) -> Result<Thread, ThreadError> {
        let mut c = chat_db(self.pool.get().await)?;
        let tx = chat_db(c.transaction().await)?;
        if chat_db(
            tx.query_opt(
                "SELECT id FROM codelocal_users WHERE id=$1 FOR UPDATE",
                &[&user],
            )
            .await,
        )?
        .is_none()
        {
            return Err(ThreadError::Missing);
        }
        let count: i64 = chat_db(
            tx.query_one(
                "SELECT COUNT(*) FROM codelocal_beta_chat_threads WHERE user_id=$1",
                &[&user],
            )
            .await,
        )?
        .get(0);
        if count >= MAX_THREADS {
            return Err(ThreadError::Limit);
        }
        let mut bytes = [0; 16];
        chat_db(getrandom::fill(&mut bytes))?;
        let id = hex::encode(bytes);
        let now = now_millis();
        let row=chat_db(tx.query_one("INSERT INTO codelocal_beta_chat_threads(user_id,id,title,model,endpoint_binding,created_at,updated_at) VALUES($1,$2,'New conversation',$3,$4,$5,$5) RETURNING id,title,model,created_at,updated_at",&[&user,&id,&model,&binding,&now]).await)?;
        chat_db(tx.commit().await)?;
        Ok(thread_row(&row))
    }
    pub(crate) async fn rename_chat_thread(
        &self,
        user: &str,
        id: &str,
        title: &str,
    ) -> Result<Thread, ThreadError> {
        let c = chat_db(self.pool.get().await)?;
        let r=chat_db(c.query_opt("UPDATE codelocal_beta_chat_threads SET title=$3,updated_at=GREATEST(updated_at+1,$4) WHERE user_id=$1 AND id=$2 RETURNING id,title,model,created_at,updated_at",&[&user,&id,&title,&now_millis()]).await)?.ok_or(ThreadError::Missing)?;
        Ok(thread_row(&r))
    }
    #[cfg(test)]
    pub(crate) async fn chat_history(
        &self,
        user: &str,
        id: &str,
    ) -> Result<Vec<ChatMessage>, ThreadError> {
        Ok(self.chat_history_page(user, id, None, 25).await?.messages)
    }
    pub(crate) async fn chat_history_page(
        &self,
        user: &str,
        id: &str,
        before: Option<i64>,
        limit: i64,
    ) -> Result<crate::chat_threads::HistoryPage, ThreadError> {
        if !(1..=25).contains(&limit) || before.is_some_and(|n| n <= 0) {
            return Err(ThreadError::Storage);
        }
        let c = chat_db(self.pool.get().await)?;
        let rows=chat_db(c.query("SELECT t.id,m.user_text,m.assistant_text,m.sequence FROM codelocal_beta_chat_threads t LEFT JOIN LATERAL (SELECT user_text,assistant_text,sequence FROM codelocal_beta_chat_turns WHERE user_id=t.user_id AND thread_id=t.id AND ($3::bigint IS NULL OR sequence<$3) ORDER BY sequence DESC LIMIT $4) m ON true WHERE t.user_id=$1 AND t.id=$2 ORDER BY m.sequence DESC",&[&user,&id,&before,&(limit+1)]).await)?;
        if rows.is_empty() {
            return Err(ThreadError::Missing);
        }
        let mut pairs: Vec<_> = rows
            .into_iter()
            .filter_map(|r| {
                Some((
                    r.get::<_, Option<i64>>(3)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            })
            .collect();
        let more = pairs.len() > limit as usize;
        pairs.truncate(limit as usize);
        let next_before = if more {
            pairs.last().map(|p| p.0)
        } else {
            None
        };
        let messages = pairs
            .into_iter()
            .rev()
            .flat_map(|(_, u, a)| {
                [
                    ChatMessage {
                        role: "user",
                        content: u,
                    },
                    ChatMessage {
                        role: "assistant",
                        content: a,
                    },
                ]
            })
            .collect();
        Ok(crate::chat_threads::HistoryPage {
            messages,
            next_before,
            limit: limit * 2,
        })
    }
    pub(crate) async fn chat_request_outcome(
        &self,
        user: &str,
        id: &str,
        request: &str,
    ) -> Result<crate::chat_threads::RequestOutcome, ThreadError> {
        let c = chat_db(self.pool.get().await)?;
        let row=chat_db(c.query_opt("SELECT t.active_request,t.active_until,a.request_id,m.assistant_text,m.truncated FROM codelocal_beta_chat_threads t LEFT JOIN codelocal_beta_chat_attempts a ON a.user_id=t.user_id AND a.thread_id=t.id AND a.request_id=$3 LEFT JOIN codelocal_beta_chat_turns m ON m.user_id=t.user_id AND m.thread_id=t.id AND m.request_id=$3 WHERE t.user_id=$1 AND t.id=$2",&[&user,&id,&request]).await)?.ok_or(ThreadError::Missing)?;
        let active: Option<String> = row.get(0);
        let until: i64 = row.get(1);
        let attempt: Option<String> = row.get(2);
        let reply: Option<String> = row.get(3);
        let truncated: Option<bool> = row.get(4);
        let state = crate::chat_threads::request_state(
            reply.is_some(),
            active.as_deref() == Some(request) && until > now_millis(),
            attempt.is_some(),
        );
        Ok(crate::chat_threads::RequestOutcome {
            state,
            reply,
            truncated,
        })
    }
    pub(crate) async fn remove_chat_thread(
        &self,
        user: &str,
        id: &str,
        delete: bool,
    ) -> Result<(), ThreadError> {
        let mut c = chat_db(self.pool.get().await)?;
        let tx = chat_db(c.transaction().await)?;
        let r=chat_db(tx.query_opt("SELECT active_until FROM codelocal_beta_chat_threads WHERE user_id=$1 AND id=$2 FOR UPDATE",&[&user,&id]).await)?.ok_or(ThreadError::Missing)?;
        let now = now_millis();
        if r.get::<_, i64>(0) > now {
            return Err(ThreadError::Busy);
        }
        if delete {
            chat_db(
                tx.execute(
                    "DELETE FROM codelocal_beta_chat_threads WHERE user_id=$1 AND id=$2",
                    &[&user, &id],
                )
                .await,
            )?;
        } else {
            chat_db(
                tx.execute(
                    "DELETE FROM codelocal_beta_chat_turns WHERE user_id=$1 AND thread_id=$2",
                    &[&user, &id],
                )
                .await,
            )?;
            chat_db(tx.execute("UPDATE codelocal_beta_chat_threads SET revision=revision+1,active_request=NULL,active_until=0,updated_at=GREATEST(updated_at+1,$3) WHERE user_id=$1 AND id=$2",&[&user,&id,&now]).await)?;
        }
        chat_db(tx.commit().await)?;
        Ok(())
    }
    pub(crate) async fn reserve_chat_turn(
        &self,
        user: &str,
        id: &str,
        model: &str,
        binding: &str,
        request: &str,
    ) -> Result<ReservedTurn, ThreadError> {
        let mut c = chat_db(self.pool.get().await)?;
        let tx = chat_db(c.transaction().await)?;
        // Serialize per-account attempt quota, then per-thread reservation.
        if chat_db(
            tx.query_opt(
                "SELECT id FROM codelocal_users WHERE id=$1 FOR UPDATE",
                &[&user],
            )
            .await,
        )?
        .is_none()
        {
            return Err(ThreadError::Missing);
        }
        let r=chat_db(tx.query_opt("SELECT model,endpoint_binding,active_until FROM codelocal_beta_chat_threads WHERE user_id=$1 AND id=$2 FOR UPDATE",&[&user,&id]).await)?.ok_or(ThreadError::Missing)?;
        if r.get::<_, String>(0) != model || r.get::<_, String>(1) != binding {
            return Err(ThreadError::RouteChanged);
        }
        let now = now_millis();
        if r.get::<_, i64>(2) > now {
            return Err(ThreadError::Busy);
        }
        let count: i64 = chat_db(
            tx.query_one(
                "SELECT COUNT(*) FROM codelocal_beta_chat_turns WHERE user_id=$1 AND thread_id=$2",
                &[&user, &id],
            )
            .await,
        )?
        .get(0);
        if count >= MAX_TURNS {
            return Err(ThreadError::Limit);
        }
        let attempts: i64 = chat_db(
            tx.query_one(
                "SELECT COUNT(*) FROM codelocal_beta_chat_attempts WHERE user_id=$1",
                &[&user],
            )
            .await,
        )?
        .get(0);
        if attempts >= 10000 {
            return Err(ThreadError::Limit);
        }
        if chat_db(tx.execute("INSERT INTO codelocal_beta_chat_attempts(user_id,request_id,created_at,thread_id) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING",&[&user,&request,&now,&id]).await)?!=1{return Err(ThreadError::Duplicate);}
        let rows=chat_db(tx.query("SELECT user_text,assistant_text FROM codelocal_beta_chat_turns WHERE user_id=$1 AND thread_id=$2 ORDER BY sequence DESC LIMIT 10",&[&user,&id]).await)?;
        chat_db(tx.execute("UPDATE codelocal_beta_chat_threads SET active_request=$3,active_until=$4 WHERE user_id=$1 AND id=$2",&[&user,&id,&request,&(now+LEASE_MS)]).await)?;
        chat_db(tx.commit().await)?;
        Ok(ReservedTurn {
            history: chat_pairs(rows),
        })
    }
    pub(crate) async fn release_chat_turn(
        &self,
        user: &str,
        id: &str,
        request: &str,
    ) -> Result<(), ThreadError> {
        let c = chat_db(self.pool.get().await)?;
        chat_db(c.execute("UPDATE codelocal_beta_chat_threads SET active_request=NULL,active_until=0 WHERE user_id=$1 AND id=$2 AND active_request=$3",&[&user,&id,&request]).await)?;
        Ok(())
    }
    pub(crate) async fn finish_chat_turn(
        &self,
        user: &str,
        id: &str,
        request: &str,
        user_text: &str,
        assistant_text: &str,
        truncated: bool,
    ) -> Result<(), ThreadError> {
        if user_text.is_empty()
            || user_text.len() > 8192
            || assistant_text.is_empty()
            || assistant_text.len() > 131072
        {
            return Err(ThreadError::Storage);
        }
        let mut c = chat_db(self.pool.get().await)?;
        let tx = chat_db(c.transaction().await)?;
        let now = now_millis();
        let r=chat_db(tx.query_opt("UPDATE codelocal_beta_chat_threads SET revision=revision+1,active_request=NULL,active_until=0,updated_at=GREATEST(updated_at+1,$4) WHERE user_id=$1 AND id=$2 AND active_request=$3 AND active_until>$4 RETURNING revision",&[&user,&id,&request,&now]).await)?.ok_or(ThreadError::Busy)?;
        let revision: i64 = r.get(0);
        chat_db(tx.execute("INSERT INTO codelocal_beta_chat_turns(user_id,thread_id,request_id,sequence,user_text,assistant_text,truncated,created_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8)",&[&user,&id,&request,&revision,&user_text,&assistant_text,&truncated,&now]).await)?;
        chat_db(tx.commit().await)?;
        Ok(())
    }
}
