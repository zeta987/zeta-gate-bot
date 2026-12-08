use rusqlite::{Connection, params};
use zeta_gate::clock::Clock;

use super::*;

// These synthetic accounts fall outside the holdout for CHAT and the fixture's learner key.
const ACCOUNTS: [i64; 15] = [
    8_000_000_102,
    8_000_000_103,
    8_000_000_104,
    8_000_000_105,
    8_000_000_108,
    8_000_000_109,
    8_000_000_110,
    8_000_000_111,
    8_000_000_114,
    8_000_000_116,
    8_000_000_117,
    8_000_000_118,
    8_000_000_120,
    8_000_000_121,
    8_000_000_122,
];

async fn join(fixture: &Fixture, user_id: i64) {
    let mut account = user(user_id);
    account["is_premium"] = json!(true);
    fixture
        .dispatch(
            "chat_member",
            json!({
                "chat": group(CHAT), "from": account, "date": fixture.clock.unix_seconds(),
                "old_chat_member": {"status": "left", "user": account},
                "new_chat_member": {"status": "member", "user": account}
            }),
        )
        .await;
}

fn state_and_counts(conn: &Connection) -> (String, i64, i64) {
    conn.query_row(
        "SELECT state, count(h.user_id), count(h.last_non_raid_ban_at)
         FROM join_rules r LEFT JOIN join_rule_hits h ON r.id=h.rule_id AND h.action='ban'
         WHERE r.id=1 GROUP BY r.id",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

#[tokio::test]
async fn raid_rule_bans_do_not_count_toward_the_spike_breaker() {
    for during_raid in [true, false] {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let path = dir.path().join("join-rule-spike-raid.db");
        let mut fixture = Fixture::open_at(
            "enforce",
            true,
            &[
                ("LEARNER_MODE", "on"),
                ("RAID_JOINS_PER_MINUTE", "50"),
                ("RAID_JOINS_PER_5_MINUTES", "50"),
            ],
            &path,
        )
        .await;
        let conn = Connection::open(path).unwrap();
        conn.execute(
            "INSERT INTO join_rules(id,traits,cutoff,evidence_group,state,created_at,shadow_since,state_changed_at,proposal)
             VALUES(1,'latin_name+new_account+premium',8000000000,'moderator_removal','active',?1,?1,?2,'{}')",
            params![NOW - 3_600, NOW - 1],
        )
        .unwrap();
        fixture.start_join_rule_learner();
        if during_raid {
            fixture.verifier.raid_on(CHAT).await.unwrap();
        }

        for account in ACCOUNTS {
            join(&fixture, account).await;
        }

        let expected_bans = if during_raid { 15 } else { 11 };
        let bans = fixture.calls("banChatMember");
        assert_eq!(bans.len(), expected_bans);
        assert!(bans.iter().all(|ban| ban.get("until_date").is_none()));
        if during_raid {
            assert_eq!(state_and_counts(&conn), ("active".into(), 15, 0));
            assert!(fixture.verifier.raid_off(CHAT).await.unwrap());
            fixture.clock.advance(Duration::from_secs(1));
            join(&fixture, 8_000_000_119).await;
            assert_eq!(state_and_counts(&conn), ("active".into(), 16, 1));
        } else {
            assert_eq!(state_and_counts(&conn), ("suspended".into(), 11, 11));
            assert!(fixture.db.active_session(CHAT, ACCOUNTS[11]).await.unwrap().is_some());
        }
    }
}
