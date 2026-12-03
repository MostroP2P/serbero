//! The append-only `events` table: the audit trail of everything Serbero
//! observed or did (`docs/spec.md` §8).

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use crate::error::{Error, Result};

#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub id: i64,
    pub dispute_id: String,
    pub session_id: Option<String>,
    pub kind: String,
    pub payload: Value,
    pub created_at: i64,
}

#[derive(Debug, Clone)]
pub struct NewEvent<'a> {
    pub dispute_id: &'a str,
    pub session_id: Option<&'a str>,
    /// snake_case identifier, e.g. `notification_sent`.
    pub kind: &'a str,
    /// Structured details. Never message text or secrets.
    pub payload: Value,
    pub now: i64,
}

/// Appends an event and returns its id.
pub fn append(conn: &Connection, event: &NewEvent<'_>) -> Result<i64> {
    if event.kind.is_empty() {
        return Err(Error::Schema("event kind must not be empty".into()));
    }
    conn.execute(
        "INSERT INTO events (dispute_id, session_id, kind, payload_json, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            event.dispute_id,
            event.session_id,
            event.kind,
            event.payload.to_string(),
            event.now,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// The newest `notification_sent` event of one kind to one solver (hex
/// pubkey), across disputes, sent no later than `until`: what a solver's
/// reply written at `until` most likely answers.
pub fn last_notification_to(
    conn: &Connection,
    solver: &str,
    notification: &str,
    until: i64,
) -> Result<Option<Event>> {
    let id: Option<(i64, String)> = conn
        .query_row(
            "SELECT id, dispute_id FROM events
             WHERE kind = 'notification_sent'
               AND json_extract(payload_json, '$.solver') = ?1
               AND json_extract(payload_json, '$.notification') = ?2
               AND created_at <= ?3
             ORDER BY id DESC LIMIT 1",
            rusqlite::params![solver, notification, until],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((id, dispute_id)) = id else {
        return Ok(None);
    };
    Ok(list_for_dispute(conn, &dispute_id)?
        .into_iter()
        .find(|event| event.id == id))
}

/// Whether `subject` about `dispute_id` is already queued for `observer`
/// (hex pubkey).
pub fn observer_queued(
    conn: &Connection,
    dispute_id: &str,
    observer: &str,
    subject: &str,
) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM events
             WHERE dispute_id = ?1 AND kind = 'observer_pending'
               AND json_extract(payload_json, '$.observer') = ?2
               AND json_extract(payload_json, '$.subject') = ?3)",
        params![dispute_id, observer, subject],
        |row| row.get(0),
    )?)
}

/// An observer notice queued and not delivered yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObserverNotice {
    pub dispute_id: String,
    /// Hex pubkey.
    pub observer: String,
    pub subject: String,
    pub failures: u32,
    pub last_failure: Option<i64>,
}

/// Observer notices queued since `since` without an `observer_notified`
/// for the same dispute, observer and subject, oldest first, with their
/// failed attempts.
pub fn pending_observer_notices(conn: &Connection, since: i64) -> Result<Vec<ObserverNotice>> {
    let mut stmt = conn.prepare(
        "WITH queued AS (
             SELECT id, dispute_id,
                    json_extract(payload_json, '$.observer') AS observer,
                    json_extract(payload_json, '$.subject') AS subject
             FROM events WHERE kind = 'observer_pending' AND created_at >= ?1
         ), attempts AS (
             SELECT dispute_id, kind, created_at,
                    json_extract(payload_json, '$.observer') AS observer,
                    json_extract(payload_json, '$.subject') AS subject
             FROM events
             WHERE kind IN ('observer_notified', 'observer_failed') AND created_at >= ?1
         )
         SELECT q.dispute_id, q.observer, q.subject,
                (SELECT count(*) FROM attempts a
                  WHERE a.kind = 'observer_failed' AND a.dispute_id = q.dispute_id
                    AND a.observer = q.observer AND a.subject = q.subject),
                (SELECT max(a.created_at) FROM attempts a
                  WHERE a.kind = 'observer_failed' AND a.dispute_id = q.dispute_id
                    AND a.observer = q.observer AND a.subject = q.subject)
         FROM queued q
         WHERE NOT EXISTS (SELECT 1 FROM attempts a
                           WHERE a.kind = 'observer_notified' AND a.dispute_id = q.dispute_id
                             AND a.observer = q.observer AND a.subject = q.subject)
         ORDER BY q.id",
    )?;
    let rows = stmt.query_map(params![since], |row| {
        Ok(ObserverNotice {
            dispute_id: row.get(0)?,
            observer: row.get(1)?,
            subject: row.get(2)?,
            failures: row.get(3)?,
            last_failure: row.get(4)?,
        })
    })?;
    rows.map(|r| r.map_err(Into::into)).collect()
}

/// Disputes with a `pending` event since `since` that no later `done` event
/// closed, oldest first: work to retry, such as an undelivered notice.
pub fn still_pending(
    conn: &Connection,
    pending: &str,
    done: &str,
    since: i64,
) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT p.dispute_id FROM events p
         WHERE p.kind = ?1 AND p.created_at >= ?3
           AND NOT EXISTS (SELECT 1 FROM events d
                           WHERE d.dispute_id = p.dispute_id AND d.kind = ?2 AND d.id > p.id)
         GROUP BY p.dispute_id
         ORDER BY min(p.id)",
    )?;
    let rows = stmt.query_map(params![pending, done, since], |row| row.get(0))?;
    rows.map(|r| r.map_err(Into::into)).collect()
}

// The `done` lookup is bounded by the pending event's dispute so it uses
// `idx_events_dispute`: unbounded, it scans the whole table once per
// pending event, every timer tick, while holding the store lock.
const OPEN_BRIEFS_SQL: &str = "SELECT p.session_id FROM events p
     WHERE p.kind = ?1 AND p.session_id IS NOT NULL
       AND NOT EXISTS (SELECT 1 FROM events d
                       WHERE d.dispute_id = p.dispute_id
                         AND d.kind = ?2 AND d.session_id = p.session_id
                         AND json_extract(d.payload_json, '$.pending') = p.id)
     GROUP BY p.session_id
     ORDER BY min(p.id)";

/// Sessions with a `pending` event that no `done` event names by its id
/// (`{"pending": <id>}`), oldest first. Unlike [`still_pending`], another
/// brief delivered later in the same dispute does not hide one.
pub fn sessions_with_open_briefs(
    conn: &Connection,
    pending: &str,
    done: &str,
) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(OPEN_BRIEFS_SQL)?;
    let rows = stmt.query_map(params![pending, done], |row| row.get(0))?;
    rows.map(|r| r.map_err(Into::into)).collect()
}

/// A mediated dispute that reached its final status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    pub dispute_id: String,
    pub status: String,
    pub by_parties: bool,
}

/// Mediated disputes resolved since `since` whose closing (thanks and final
/// report) was not completed, oldest first: a `resolved` event, a session,
/// and no `finished` event.
pub fn unfinished_resolutions(conn: &Connection, since: i64) -> Result<Vec<Resolution>> {
    let mut stmt = conn.prepare(
        "SELECT e.dispute_id,
                json_extract(e.payload_json, '$.status'),
                json_extract(e.payload_json, '$.resolved_by')
         FROM events e
         WHERE e.kind = 'resolved' AND e.created_at >= ?1
           AND EXISTS (SELECT 1 FROM sessions s WHERE s.dispute_id = e.dispute_id)
           AND NOT EXISTS (SELECT 1 FROM events f
                           WHERE f.dispute_id = e.dispute_id AND f.kind = 'finished')
         ORDER BY e.id",
    )?;
    let rows = stmt.query_map([since], |row| {
        Ok(Resolution {
            dispute_id: row.get(0)?,
            status: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            by_parties: row.get::<_, Option<String>>(2)?.as_deref() == Some("parties"),
        })
    })?;
    rows.map(|r| r.map_err(Into::into)).collect()
}

/// Whether a `solver_feedback` from this source DM was already recorded.
pub fn feedback_recorded(conn: &Connection, source: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM events
             WHERE kind = 'solver_feedback' AND json_extract(payload_json, '$.source') = ?1
             LIMIT 1",
            [source],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Events for one dispute, oldest first.
pub fn list_for_dispute(conn: &Connection, dispute_id: &str) -> Result<Vec<Event>> {
    let mut stmt = conn.prepare(
        "SELECT id, dispute_id, session_id, kind, payload_json, created_at
         FROM events WHERE dispute_id = ?1 ORDER BY id",
    )?;
    let rows = stmt.query_map([dispute_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, i64>(5)?,
        ))
    })?;
    rows.map(|row| {
        let (id, dispute_id, session_id, kind, payload_json, created_at) = row?;
        let payload = serde_json::from_str(&payload_json)
            .map_err(|e| Error::Schema(format!("event {id} has invalid payload: {e}")))?;
        Ok(Event {
            id,
            dispute_id,
            session_id,
            kind,
            payload,
            created_at,
        })
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::store::Store;

    fn event<'a>(dispute_id: &'a str, kind: &'a str, now: i64) -> NewEvent<'a> {
        NewEvent {
            dispute_id,
            session_id: None,
            kind,
            payload: json!({ "solver": "abc", "ok": true }),
            now,
        }
    }

    #[test]
    fn the_open_briefs_lookup_searches_done_events_by_dispute() {
        let store = Store::open_in_memory().unwrap();
        let mut stmt = store
            .conn()
            .prepare(&format!("EXPLAIN QUERY PLAN {OPEN_BRIEFS_SQL}"))
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map(params!["brief_pending", "brief_sent"], |row| row.get(3))
            .unwrap()
            .map(Result::unwrap)
            .collect();

        assert!(
            plan.iter()
                .any(|step| step.contains("SEARCH d USING INDEX idx_events_dispute")),
            "{plan:?}"
        );
    }

    #[test]
    fn the_last_notification_of_a_kind_to_a_solver_is_found() {
        let store = Store::open_in_memory().unwrap();
        let sent = |dispute: &str, notification: &str, solver: &str, at: i64| {
            append(
                store.conn(),
                &NewEvent {
                    dispute_id: dispute,
                    session_id: None,
                    kind: "notification_sent",
                    payload: json!({ "notification": notification, "solver": solver }),
                    now: at,
                },
            )
            .unwrap();
        };
        sent("d1", "brief", "aa", 10);
        sent("d2", "brief", "aa", 20);
        sent("d3", "update", "aa", 30);
        sent("d4", "brief", "bb", 40);

        let last = last_notification_to(store.conn(), "aa", "brief", 100)
            .unwrap()
            .unwrap();

        assert_eq!(last.dispute_id, "d2");
        assert_eq!(
            last_notification_to(store.conn(), "aa", "brief", 15)
                .unwrap()
                .unwrap()
                .dispute_id,
            "d1",
            "a reply written before the second brief"
        );
        assert!(
            last_notification_to(store.conn(), "cc", "brief", 100)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_mediated_resolution_is_unfinished_until_finished() {
        let store = crate::store::sessions::testing::store_with_session();
        let resolved = |dispute_id, by, now| NewEvent {
            dispute_id,
            session_id: None,
            kind: "resolved",
            payload: json!({ "status": "seller-refunded", "resolved_by": by }),
            now,
        };
        append(store.conn(), &resolved("d1", "parties", 500)).unwrap();
        // No session: Serbero never mediated it.
        append(store.conn(), &resolved("d2", "solver", 500)).unwrap();

        assert_eq!(
            unfinished_resolutions(store.conn(), 400).unwrap(),
            [Resolution {
                dispute_id: "d1".into(),
                status: "seller-refunded".into(),
                by_parties: true,
            }]
        );
        assert!(
            unfinished_resolutions(store.conn(), 600)
                .unwrap()
                .is_empty(),
            "too old"
        );

        append(store.conn(), &event("d1", "finished", 510)).unwrap();

        assert!(
            unfinished_resolutions(store.conn(), 400)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_pending_event_stays_pending_until_a_later_done_event() {
        let store = Store::open_in_memory().unwrap();
        append(store.conn(), &event("d1", "notice_pending", 10)).unwrap();
        append(store.conn(), &event("d2", "notice_pending", 11)).unwrap();
        append(store.conn(), &event("d3", "notice_pending", 1)).unwrap();

        assert_eq!(
            still_pending(store.conn(), "notice_pending", "notice_sent", 5).unwrap(),
            ["d1", "d2"],
            "d3 is too old"
        );

        append(store.conn(), &event("d1", "notice_sent", 12)).unwrap();
        append(store.conn(), &event("d2", "notice_sent", 12)).unwrap();
        append(store.conn(), &event("d2", "notice_pending", 13)).unwrap();

        assert_eq!(
            still_pending(store.conn(), "notice_pending", "notice_sent", 5).unwrap(),
            ["d2"],
            "pending again after the last notice"
        );
    }

    #[test]
    fn appended_events_are_listed_in_order() {
        let store = Store::open_in_memory().unwrap();
        append(store.conn(), &event("d1", "detected", 10)).unwrap();
        append(store.conn(), &event("d1", "notification_sent", 11)).unwrap();
        append(store.conn(), &event("d2", "detected", 12)).unwrap();

        let events = list_for_dispute(store.conn(), "d1").unwrap();

        let kinds: Vec<_> = events.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(kinds, ["detected", "notification_sent"]);
        assert_eq!(events[1].payload, json!({ "solver": "abc", "ok": true }));
        assert_eq!(events[1].created_at, 11);
    }

    #[test]
    fn session_id_is_kept() {
        let store = Store::open_in_memory().unwrap();
        let new = NewEvent {
            session_id: Some("s1"),
            ..event("d1", "session_opened", 10)
        };

        append(store.conn(), &new).unwrap();

        let events = list_for_dispute(store.conn(), "d1").unwrap();
        assert_eq!(events[0].session_id.as_deref(), Some("s1"));
    }

    #[test]
    fn empty_kind_is_rejected() {
        let store = Store::open_in_memory().unwrap();

        assert!(append(store.conn(), &event("d1", "", 10)).is_err());
    }

    #[test]
    fn unknown_dispute_has_no_events() {
        let store = Store::open_in_memory().unwrap();

        assert!(list_for_dispute(store.conn(), "nope").unwrap().is_empty());
    }
}
