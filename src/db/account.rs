use std::future::Future;

use rusqlite::{OptionalExtension, params};

use super::{ACTIVE, Db, DbError};
use crate::spam::{Destination, url_host_key};

/// Check a canonical destination value within one chat.
pub trait ConfirmedDestinations: Sync {
    fn confirmed_destination(&self, chat_id: i64, value: &str) -> impl Future<Output = bool> + Send;

    /// Check the canonical destination and the engine's non-shared host alias.
    fn confirmed_destination_with_alias(
        &self,
        chat_id: i64,
        destination: &Destination,
    ) -> impl Future<Output = bool> + Send {
        async move {
            if self.confirmed_destination(chat_id, &destination.value).await {
                return true;
            }
            match url_host_key(destination) {
                Some(alias) => self.confirmed_destination(chat_id, &alias).await,
                None => false,
            }
        }
    }
}

impl ConfirmedDestinations for Db {
    async fn confirmed_destination(&self, chat_id: i64, value: &str) -> bool {
        let value = value.to_owned();
        let result = self
            .call(move |conn| {
                conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM destinations WHERE chat_id=?1 AND value=?2 AND state='confirmed')",
                    params![chat_id, value],
                    |row| row.get(0),
                )
            })
            .await;
        match result {
            Ok(confirmed) => confirmed,
            Err(error) => {
                tracing::warn!(%error, "account scan registry unavailable");
                false
            }
        }
    }
}

impl Db {
    /// Store a match for a session that is still pending or under review.
    pub async fn set_account_flag(&self, sid: &str, flag: &str) -> Result<(), DbError> {
        let sid = sid.to_owned();
        let flag = flag.to_owned();
        self.call(move |conn| {
            conn.execute(
                "INSERT INTO session_meta(sid, account_flag)
                 SELECT sid, ?2 FROM sessions WHERE sid=?1 AND status IN (?3, ?4)
                 ON CONFLICT(sid) DO UPDATE SET account_flag=excluded.account_flag",
                params![sid, flag, ACTIVE[0], ACTIVE[1]],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn account_flag(&self, sid: &str) -> Result<Option<String>, DbError> {
        let sid = sid.to_owned();
        self.call(move |conn| {
            conn.query_row("SELECT account_flag FROM session_meta WHERE sid=?", [sid], |row| {
                row.get::<_, Option<String>>(0)
            })
            .optional()
            .map(Option::flatten)
        })
        .await
    }
}
