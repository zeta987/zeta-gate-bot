use super::*;

async fn deliver(f: &Fixture, user: i64, id: i64, date: i64, edited: bool, extra: Value) {
    let mut message = json!({
        "chat":{"id":CHAT,"type":"supergroup"}, "from":person(user), "message_id":id, "date":date
    });
    message
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    let kind = if edited { "edited_message" } else { "message" };
    f.dispatch.dispatch(Update::from_raw(json!({(kind):message}))).await;
}

#[tokio::test]
async fn short_posts_count_across_days_without_credit_and_edits_block_on_the_edit_day() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("activity.sqlite");
    let f = Fixture::open(&path, true, "180").await;
    let sql = Connection::open(&path).unwrap();
    let first = NOW - 2 * DAY;
    f.clock.set(UNIX_EPOCH + Duration::from_secs(first as u64));
    deliver(&f, USER, 1, first, false, json!({"text":"早安"})).await;
    f.clock.advance(Duration::from_secs((2 * DAY) as u64));
    deliver(&f, USER, 2, NOW - 20, false, json!({"text":"晚安"})).await;
    deliver(&f, USER, 3, NOW - 10, false, json!({"text":"謝謝"})).await;
    let activities = || {
        sql.prepare(
            "SELECT day,first_at,last_at,blocked_at FROM learner_control_activity
                     WHERE chat_id=?1 AND user_id=?2 AND episode=1 ORDER BY day",
        )
        .unwrap()
        .query_map([CHAT, USER], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<i64>>(3)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
    };
    let mut expected = vec![(first / DAY, first, first, None), (NOW / DAY, NOW - 20, NOW - 10, None)];
    assert_eq!(activities(), expected);
    assert_eq!(f.db.member_meta(CHAT, USER).await.unwrap().clean_msgs, 0);
    assert_eq!(
        sql.query_row("SELECT count(credited_at) FROM learner_control_activity", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    deliver(&f, USER, 1, first, true, json!({"text":"早安大家","edit_date":NOW-1})).await;
    expected[1].3 = Some(NOW - 1);
    assert_eq!(activities(), expected);
    assert_eq!(f.db.member_meta(CHAT, USER).await.unwrap().clean_msgs, 0);

    // The existing long-message credit remains independent of short activity.
    deliver(
        &f,
        USER,
        4,
        NOW,
        false,
        json!({"text":"今天傍晚出門散步的時候看到一隻小貓在公園旁邊玩耍"}),
    )
    .await;
    assert_eq!(f.db.member_meta(CHAT, USER).await.unwrap().clean_msgs, 1);
}

#[tokio::test]
async fn links_edits_and_advertising_are_adverse_but_unattributed_content_is_neutral() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("signals.sqlite");
    let f = Fixture::open(&path, true, "180").await;
    let sql = Connection::open(&path).unwrap();
    for (i, (edited, body, adverse)) in [
        (false, json!({"text":"https://example.org"}), true),
        (
            false,
            json!({"text":"早安","entities":[{"type":"text_link","offset":0,"length":2,"url":"https://example.org"}]}),
            true,
        ),
        (false, json!({"text":"看我主頁"}), true),
        (false, json!({"text":"早安","quote":{"text":"早"}}), true),
        (false, json!({"text":"早安","external_reply":{"text":"早"}}), true),
        (false, json!({"poll":{"question":"午餐","options":[]}}), true),
        (false, json!({"text":"早安🍇🍇"}), true),
        (false, json!({"text":"出售現貨，歡迎諮詢，秒發包換"}), true),
        (true, json!({"text":"這是編輯過的訊息"}), true),
        (
            false,
            json!({"text":"早安","forward_origin":{"type":"hidden_user"}}),
            false,
        ),
        (false, json!({"text":"晚安","via_bot":{"id":91,"is_bot":true}}), false),
        (false, json!({"sticker":{"file_id":"example"}}), false),
        (false, json!({"text":"🍇"}), false),
    ]
    .into_iter()
    .enumerate()
    {
        let user = USER + i as i64;
        deliver(&f, user, user, NOW, edited, body).await;
        let actual = sql
            .query_row(
                "SELECT count(*),count(first_at),count(last_at),max(blocked_at),count(credited_at)
             FROM learner_control_activity WHERE chat_id=?1 AND user_id=?2",
                [CHAT, user],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            actual,
            (i64::from(adverse), 0, 0, adverse.then_some(NOW), 0),
            "case {i}"
        );
        assert_eq!(f.db.member_meta(CHAT, user).await.unwrap().clean_msgs, 0);
    }
}

#[tokio::test]
async fn actual_credit_uses_post_time_and_formatting_edits_only_block_the_original_author() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("credit.sqlite");
    let f = Fixture::open(&path, true, "180").await;
    let sql = Connection::open(&path).unwrap();
    let posted = NOW - 60;
    let text = "今天傍晚出門散步的時候看到一隻小貓在公園旁邊玩耍";
    let activity = || {
        sql.query_row(
            "SELECT credited_at,blocked_at FROM learner_control_activity WHERE chat_id=?1 AND user_id=?2",
            [CHAT, USER],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?)),
        )
        .unwrap()
    };
    deliver(&f, USER, 1, posted, false, json!({"text":text})).await;
    let original = f.db.latest_revision(CHAT, 1).await.unwrap().unwrap();
    assert_eq!(activity(), (posted, None));
    // Duplicate delivery and an uncredited repost cannot move the credit timestamp.
    deliver(&f, USER, 1, posted, false, json!({"text":text})).await;
    deliver(&f, USER, 2, NOW - 50, false, json!({"text":text})).await;
    let formatted = json!({"text":text,"edit_date":NOW-5,"entities":[{"type":"bold","offset":0,"length":2}]});
    deliver(&f, USER + 1, 1, posted, true, formatted.clone()).await;
    deliver(&f, USER, 1, posted + 1, true, formatted.clone()).await;
    assert_eq!(activity(), (posted, None));
    deliver(&f, USER, 1, posted, true, formatted).await;
    assert_eq!(activity(), (posted, Some(NOW - 5)));
    deliver(&f, USER, 1, posted, true, json!({"text":text})).await;
    assert_eq!(activity(), (posted, Some(NOW)));
    assert_eq!(f.db.member_meta(CHAT, USER).await.unwrap().clean_msgs, 1);
    assert_eq!(f.db.latest_revision(CHAT, 1).await.unwrap().unwrap(), original);
}
