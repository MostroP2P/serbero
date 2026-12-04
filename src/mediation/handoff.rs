//! Handing a session to a human (`docs/spec.md` §7.6): the brief and the
//! transcript to the solvers, the notice to the parties, and afterwards the
//! parties' new messages forwarded as updates.

use std::collections::HashSet;

use nostr_sdk::prelude::PublicKey;
use serde_json::{Value, json};

use super::{Mediator, ReadyJudge};
use crate::chat::{Outbound, send_to_party, send_while_mediating};
use crate::config::Permission;
use crate::error::{Error, Result};
use crate::judge::Answers;
use crate::judge::brief::{self, Brief, BriefQuestions};
use crate::judge::facts::Facts;
use crate::nostr::dm::DmSender;
use crate::notifier::{Solver, notify_solvers};
use crate::policy::{Action, HandoffReason};
use crate::solver::{self, BriefInput, Line, Order, Reading, Speaker, Subject};
use crate::store::messages::{self, Direction, Message};
use crate::store::sessions::{self, Party, Session};
use crate::store::{disputes, evaluations, events};

/// The party notice sent on every handoff (`docs/messages.md` §2).
pub(super) const HANDOFF_NOTICE: &str = "handoff_notice";

/// Event kinds that record the last party message the solvers have seen.
const HANDOFF_EVENT: &str = "handoff";
const UPDATE_EVENT: &str = "update_sent";

/// A brief no solver has received yet, recorded before it is sent; the
/// timer task retries it until a `brief_sent` event closes it.
pub const BRIEF_PENDING: &str = "brief_pending";
/// Closes a `brief_pending` event (`{"pending": <its id>}`) once every
/// recipient solver received the whole brief.
pub(super) const BRIEF_SENT: &str = "brief_sent";
/// One solver received a pending brief in full (`{"pending": <its id>,
/// "solver": <hex pubkey>}`), so retries leave that solver out.
const BRIEF_DELIVERED_TO: &str = "brief_delivered_to";

/// The `brief_pending` payload of a takeover's brief, recorded by the
/// notifier in the transaction that supersedes the session.
pub fn takeover_brief() -> Value {
    json!({ "taken_over": true })
}

/// The last turn's judge reading, when there is one.
#[derive(Debug, Clone, Copy)]
pub struct TurnReading<'a> {
    pub state: &'a Value,
    pub answers: &'a Answers,
    pub facts: &'a Facts,
    /// The newest stored message id in `state`.
    pub last_message_id: i64,
}

/// What a brief evaluation judged.
struct JudgedState<'a> {
    question_set: &'a str,
    last_message_id: i64,
}

/// Who gets the brief: the solver assigned to the dispute if Serbero knows
/// one, otherwise every `write` solver, otherwise every solver
/// (`docs/spec.md` §7.6).
pub fn recipients(solvers: &[Solver], assigned: Option<&str>) -> Vec<Solver> {
    if let Some(assigned) = assigned {
        let chosen: Vec<Solver> = solvers
            .iter()
            .filter(|s| s.pubkey.to_hex() == assigned)
            .copied()
            .collect();
        if !chosen.is_empty() {
            return chosen;
        }
    }
    let writers: Vec<Solver> = solvers
        .iter()
        .filter(|s| s.permission == Permission::Write)
        .copied()
        .collect();
    if writers.is_empty() {
        solvers.to_vec()
    } else {
        writers
    }
}

impl<S: DmSender> Mediator<S> {
    /// Hands the session to a human. The session is claimed first, so it is
    /// handed off once and never after it ended; then the solvers are
    /// briefed and the parties told. A brief no solver received is recorded
    /// as `brief_pending`, and a notice that failed is retried by the timer
    /// task (`mediation::timers`). Returns whether this call claimed it.
    pub async fn hand_off(
        &self,
        session: &Session,
        reason: HandoffReason,
        reading: Option<TurnReading<'_>>,
        now: i64,
    ) -> Result<bool> {
        let (pending, claim) = {
            let store = self.lock_store()?;
            // One transaction: a handed-off session always has its cutoff
            // and a pending brief, even if the process stops right after.
            let tx = store.conn().unchecked_transaction()?;
            if !sessions::hand_off(&tx, &session.session_id, reason.as_str(), now)? {
                return Ok(false);
            }
            // Updates forward only messages after this cutoff.
            let last = messages::list_for_session(&tx, &session.session_id)?
                .iter()
                .map(|m| m.id)
                .max()
                .unwrap_or(0);
            events::append(
                &tx,
                &events::NewEvent {
                    dispute_id: &session.dispute_id,
                    session_id: Some(&session.session_id),
                    kind: HANDOFF_EVENT,
                    payload: json!({ "reason": reason.as_str(), "last_message_id": last }),
                    now,
                },
            )?;
            let pending = pending_brief(&tx, session, json!({ "reason": reason.as_str() }), now)?;
            let subject = Subject::Handoff(reason).text();
            let queued = self.queue_for_observers(&tx, &session.dispute_id, &subject, now)?;
            // Claimed before the commit, while the store is locked, so the
            // timer never sees this brief pending and unclaimed.
            let claim = self.briefs_in_flight.claim(pending);
            tx.commit()?;
            self.wake_observers(queued);
            (pending, claim)
        };
        // A solver who did not get all of it (or no solver configured)
        // leaves the brief pending, and the timer task retries it.
        self.send_brief(session, pending, Subject::Handoff(reason), reading, now)
            .await?;
        drop(claim);
        for party in [Party::Buyer, Party::Seller] {
            // The timer may have sent it while the brief went out.
            if self.received(session, party, HANDOFF_NOTICE)? {
                continue;
            }
            if let Err(e) = self.send_template(session, party, HANDOFF_NOTICE).await {
                tracing::warn!(session_id = %session.session_id, %party, error = %e, "handoff notice not sent; the timer retries it");
            }
        }
        Ok(true)
    }

    /// Asks the judge the brief questions (when a reading exists), then
    /// sends the brief and the transcript to the recipients. Returns how
    /// many solvers received the brief.
    /// Sends a pending brief to each recipient solver that has not received
    /// it in full yet, records who did, and closes it once every recipient
    /// has. A solver who missed a part gets the whole brief again on a
    /// retry; one who got it all is never sent it again.
    pub(super) async fn send_brief(
        &self,
        session: &Session,
        pending: i64,
        subject: Subject,
        reading: Option<TurnReading<'_>>,
        now: i64,
    ) -> Result<()> {
        let (all, done) = {
            let store = self.lock_store()?;
            let assigned =
                disputes::get(store.conn(), &session.dispute_id)?.and_then(|d| d.assigned_solver);
            let done: HashSet<String> =
                events::list_for_dispute(store.conn(), &session.dispute_id)?
                    .into_iter()
                    .filter(|e| e.kind == BRIEF_DELIVERED_TO)
                    .filter(|e| e.payload["pending"].as_i64() == Some(pending))
                    .filter_map(|e| e.payload["solver"].as_str().map(str::to_owned))
                    .collect();
            (recipients(&self.solvers, assigned.as_deref()), done)
        };
        if all.is_empty() {
            tracing::warn!(dispute_id = %session.dispute_id, "no solvers configured; nothing sent");
            return Ok(());
        }
        let missing: Vec<Solver> = all
            .iter()
            .filter(|s| !done.contains(&s.pubkey.to_hex()))
            .copied()
            .collect();
        let complete = if missing.is_empty() {
            Vec::new()
        } else {
            self.brief_solvers(session, subject, reading, &missing, now)
                .await?
        };
        let store = self.lock_store()?;
        let tx = store.conn().unchecked_transaction()?;
        for solver in &complete {
            append_brief_event(
                &tx,
                session,
                BRIEF_DELIVERED_TO,
                json!({ "pending": pending, "solver": solver.to_hex() }),
                now,
            )?;
        }
        if complete.len() == missing.len() {
            append_brief_event(&tx, session, BRIEF_SENT, json!({ "pending": pending }), now)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Asks the judge the brief questions (when a reading exists), then
    /// sends the brief and the transcript to `to`. Returns the solvers who
    /// received all of it.
    async fn brief_solvers(
        &self,
        session: &Session,
        subject: Subject,
        reading: Option<TurnReading<'_>>,
        to: &[Solver],
        now: i64,
    ) -> Result<Vec<PublicKey>> {
        let (messages, dispute) = {
            let store = self.lock_store()?;
            (
                messages::list_for_session(store.conn(), &session.session_id)?,
                disputes::get(store.conn(), &session.dispute_id)?,
            )
        };
        let ready = self.ready_judge();
        let brief = match (reading, &ready, brief_action(subject)) {
            (Some(reading), Some(ready), Some(action)) => {
                self.ask_brief(ready, session, reading, action, now).await
            }
            _ => Brief::default(),
        };
        let default = self.settings.default_language.as_str();
        let first_seen = dispute.as_ref().map(|d| d.first_seen_at);
        let text = solver::brief(&BriefInput {
            dispute_id: &session.dispute_id,
            subject,
            rounds: session.rounds,
            duration_secs: now - session.opened_at,
            order: Order {
                amount: session.fiat_amount.as_deref(),
                currency: session.fiat_code.as_deref(),
                payment_method: session.payment_method.as_deref(),
                created_before_dispute_secs: first_seen
                    .zip(session.order_published_at)
                    .map(|(seen, created)| seen - created),
            },
            buyer_language: session.language(Party::Buyer, default),
            seller_language: session.language(Party::Seller, default),
            reading: reading.map(|r| Reading {
                state: r.state,
                answers: r.answers,
                facts: r.facts,
                brief: &brief,
            }),
            transcript_messages: messages.len(),
        });
        let dispute_id = &session.dispute_id;
        let parts: Vec<(&str, String)> = std::iter::once(("brief", text))
            .chain(
                solver::transcript(dispute_id, &lines(&messages))
                    .into_iter()
                    .map(|part| ("transcript", part)),
            )
            .collect();
        self.deliver(to, dispute_id, &parts, now).await
    }

    /// Sends every part, in order, to each solver. Returns the solvers who
    /// received all of them: a solver who missed a part (a transcript or
    /// update chunk) is left out, so the whole message is retried.
    async fn deliver(
        &self,
        to: &[Solver],
        dispute_id: &str,
        parts: &[(&str, String)],
        now: i64,
    ) -> Result<Vec<PublicKey>> {
        if to.is_empty() {
            tracing::warn!(dispute_id, "no solvers configured; nothing sent");
            return Ok(Vec::new());
        }
        let mut complete = Vec::new();
        for solver in to {
            let mut all = true;
            for (notification, text) in parts {
                // Recorded at the send, not when the turn began: a brief
                // judged for a while must not predate a solver's reply to
                // an earlier one (`feedback::record`).
                let sent_at = crate::daemon::now().max(now);
                let sent = notify_solvers(
                    &self.store,
                    &self.sender,
                    std::slice::from_ref(solver),
                    dispute_id,
                    notification,
                    text,
                    sent_at,
                )
                .await?;
                if sent == 0 {
                    all = false;
                    break;
                }
            }
            if all {
                complete.push(solver.pubkey);
            }
        }
        Ok(complete)
    }

    /// The brief request (`docs/judgments.md` §5). A failure costs the
    /// quotes, not the brief: it is logged and an empty brief is used.
    async fn ask_brief(
        &self,
        ready: &ReadyJudge,
        session: &Session,
        reading: TurnReading<'_>,
        action: Action,
        now: i64,
    ) -> Brief {
        let state = reading.state;
        let questions = BriefQuestions::new().for_state(state);
        // A retry of an undelivered brief reuses the judgment made for it:
        // one brief request per handoff or guidance, however long delivery
        // takes.
        match self.stored_brief(session, &questions.version, &action) {
            Ok(Some(answers)) => return brief::from_answers(state, &answers, &ready.thresholds),
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(session_id = %session.session_id, error = %e, "cannot read the stored brief")
            }
        }
        let judged = match ready.judge.evaluate(state, &questions).await {
            Ok(judged) => judged,
            Err(e) => {
                tracing::warn!(session_id = %session.session_id, error = %e, "brief request failed");
                return Brief::default();
            }
        };
        let judged_state = JudgedState {
            question_set: &questions.version,
            last_message_id: reading.last_message_id,
        };
        if let Err(e) = self.record_brief(ready, session, &judged_state, &judged, &action, now) {
            tracing::error!(session_id = %session.session_id, error = %e, "cannot record the brief evaluation");
        }
        brief::from_answers(state, &judged.answers, &ready.thresholds)
    }

    /// The answers of the brief already judged for the session's current
    /// pending brief, if any: a brief evaluation for the same action made
    /// since that brief was recorded as pending.
    fn stored_brief(
        &self,
        session: &Session,
        question_set: &str,
        action: &Action,
    ) -> Result<Option<crate::judge::Answers>> {
        let action = serde_json::to_value(action)
            .map_err(|e| Error::Schema(format!("action does not serialize: {e}")))?;
        let store = self.lock_store()?;
        let since = events::list_for_dispute(store.conn(), &session.dispute_id)?
            .into_iter()
            .rev()
            .find(|e| {
                e.kind == BRIEF_PENDING && e.session_id.as_deref() == Some(&session.session_id)
            })
            .map(|e| e.created_at);
        let Some(since) = since else {
            return Ok(None);
        };
        let stored = evaluations::list_for_session(store.conn(), &session.session_id)?
            .into_iter()
            .rev()
            .find(|e| {
                e.question_set_version == question_set
                    && e.action == action
                    && e.created_at >= since
            });
        Ok(stored.and_then(|e| serde_json::from_value(e.answers).ok()))
    }

    fn record_brief(
        &self,
        ready: &ReadyJudge,
        session: &Session,
        judged_state: &JudgedState<'_>,
        judged: &crate::judge::Judged,
        action: &Action,
        now: i64,
    ) -> Result<()> {
        let answers = serde_json::to_value(&judged.answers)
            .map_err(|e| Error::Schema(format!("answers do not serialize: {e}")))?;
        let action = serde_json::to_value(action)
            .map_err(|e| Error::Schema(format!("action does not serialize: {e}")))?;
        let store = self.lock_store()?;
        evaluations::insert(
            store.conn(),
            &evaluations::NewEvaluation {
                session_id: &session.session_id,
                question_set_version: judged_state.question_set,
                judge_id: ready.judge.id(),
                // The state the judge saw, not messages that arrived since.
                last_message_id: judged_state.last_message_id,
                answers: &answers,
                action: &action,
                input_tokens: judged.input_tokens,
                latency_ms: None,
                now,
            },
        )?;
        Ok(())
    }

    /// After a handoff, forwards the party messages the solvers have not
    /// seen as one update DM (`docs/spec.md` §7.5).
    pub async fn forward_updates(&self, session: &Session, now: i64) -> Result<usize> {
        let (fresh, dispute) = {
            let store = self.lock_store()?;
            let history = events::list_for_dispute(store.conn(), &session.dispute_id)?;
            let seen = last_seen(&history, &session.session_id);
            let fresh: Vec<Message> =
                messages::list_for_session(store.conn(), &session.session_id)?
                    .into_iter()
                    .filter(|m| m.direction == Direction::In && m.id > seen)
                    .collect();
            (fresh, disputes::get(store.conn(), &session.dispute_id)?)
        };
        let Some(last) = fresh.last().map(|m| m.id) else {
            return Ok(0);
        };
        let to = recipients(
            &self.solvers,
            dispute.as_ref().and_then(|d| d.assigned_solver.as_deref()),
        );
        let parts: Vec<(&str, String)> = solver::update(&session.dispute_id, &lines(&fresh))
            .into_iter()
            .map(|part| ("update", part))
            .collect();
        if self
            .deliver(&to, &session.dispute_id, &parts, now)
            .await?
            .is_empty()
        {
            // Nobody got it: keep the messages unseen for the next attempt.
            return Ok(0);
        }
        let store = self.lock_store()?;
        events::append(
            store.conn(),
            &events::NewEvent {
                dispute_id: &session.dispute_id,
                session_id: Some(&session.session_id),
                kind: UPDATE_EVENT,
                payload: json!({ "last_message_id": last }),
                now,
            },
        )?;
        Ok(fresh.len())
    }

    /// A template rendered for a party, in its language.
    pub(super) fn render_for(
        &self,
        session: &Session,
        party: Party,
        template: &str,
        with_intro: bool,
    ) -> Result<(String, String)> {
        let lang = session.language(party, &self.settings.default_language);
        let catalog = self
            .catalogs
            .get(lang)
            .ok_or_else(|| Error::Catalog(format!("no catalog for {lang}")))?;
        let amount = match (&session.fiat_amount, &session.fiat_code) {
            (Some(value), Some(currency)) => Some(crate::catalog::Amount { value, currency }),
            _ => None,
        };
        let text = if with_intro {
            catalog.render_opening(template, amount)?
        } else {
            catalog.render(template, amount)?
        };
        Ok((text, lang.to_owned()))
    }

    /// Renders a template for a party in its language and sends it. The
    /// first message to a party in a language other than the ones it already
    /// got starts with the intro, as the opening did, so it reads the
    /// disclosure in a language it understands (`docs/messages.md`).
    pub(super) async fn send_template(
        &self,
        session: &Session,
        party: Party,
        template: &str,
    ) -> Result<()> {
        let lang = session.language(party, &self.settings.default_language);
        let with_intro = {
            let store = self.lock_store()?;
            let sent = messages::list_for_session(store.conn(), &session.session_id)?;
            super::history::needs_intro(&sent, party, lang)
        };
        let (text, lang) = self.render_for(session, party, template, with_intro)?;
        let message = Outbound {
            party,
            text: &text,
            template_id: Some(template),
            lang: Some(&lang),
        };
        // Only the notice may follow a handoff: a turn or timer that read
        // the session earlier must not ask anything after it.
        if template == HANDOFF_NOTICE {
            send_to_party(
                &self.client,
                &self.gate,
                &self.store,
                &self.keys,
                session,
                &message,
            )
            .await?;
        } else {
            send_while_mediating(
                &self.client,
                &self.gate,
                &self.store,
                &self.keys,
                session,
                &message,
            )
            .await?;
        }
        Ok(())
    }
}

/// Records a brief as pending before it is sent. Returns the event id that
/// `brief_delivered` closes.
pub(super) fn pending_brief(
    conn: &rusqlite::Connection,
    session: &Session,
    about: Value,
    now: i64,
) -> Result<i64> {
    events::append(
        conn,
        &events::NewEvent {
            dispute_id: &session.dispute_id,
            session_id: Some(&session.session_id),
            kind: BRIEF_PENDING,
            payload: about,
            now,
        },
    )
}

/// Appends one of a pending brief's delivery events.
fn append_brief_event(
    conn: &rusqlite::Connection,
    session: &Session,
    kind: &str,
    payload: Value,
    now: i64,
) -> Result<()> {
    events::append(
        conn,
        &events::NewEvent {
            dispute_id: &session.dispute_id,
            session_id: Some(&session.session_id),
            kind,
            payload,
            now,
        },
    )?;
    Ok(())
}

/// The newest message id the solvers have seen for this session.
pub(super) fn last_seen(events: &[events::Event], session_id: &str) -> i64 {
    events
        .iter()
        .filter(|e| e.session_id.as_deref() == Some(session_id))
        .filter(|e| e.kind == HANDOFF_EVENT || e.kind == UPDATE_EVENT)
        .filter_map(|e| e.payload["last_message_id"].as_i64())
        .max()
        .unwrap_or(0)
}

fn lines(messages: &[Message]) -> Vec<Line<'_>> {
    messages
        .iter()
        .map(|m| Line {
            at: m.created_at,
            speaker: match m.direction {
                Direction::In => Speaker::Party(m.party),
                Direction::Out => Speaker::Serbero(m.party),
            },
            text: &m.content,
            attachments: m.attachments,
        })
        .collect()
}

/// The judgment a brief is made with: a handoff's or a guidance's own brief
/// request (`docs/judgments.md` §5). A takeover has none: it is briefed with
/// the last turn's reading as it stands, so it costs no judge call and its
/// brief has no selected quotes.
fn brief_action(subject: Subject) -> Option<Action> {
    match subject {
        Subject::Handoff(reason) => Some(Action::Handoff(reason)),
        Subject::Guide(path) => Some(Action::Guide(path)),
        Subject::TakenOver => None,
    }
}

#[cfg(test)]
mod tests {
    use nostr_sdk::prelude::Keys;

    use super::*;

    fn solver(permission: Permission) -> Solver {
        Solver {
            pubkey: Keys::generate().public_key(),
            permission,
        }
    }

    #[test]
    fn the_assigned_solver_gets_the_brief_alone() {
        let solvers = [solver(Permission::Write), solver(Permission::Read)];
        let assigned = solvers[1].pubkey.to_hex();

        assert_eq!(recipients(&solvers, Some(&assigned)), [solvers[1]]);
    }

    #[test]
    fn without_an_assigned_solver_every_write_solver_gets_it() {
        let solvers = [
            solver(Permission::Write),
            solver(Permission::Read),
            solver(Permission::Write),
        ];

        assert_eq!(recipients(&solvers, None), [solvers[0], solvers[2]]);
        assert_eq!(
            recipients(&solvers, Some("not-a-configured-solver")),
            [solvers[0], solvers[2]],
            "an unknown assigned solver falls back"
        );
    }

    #[test]
    fn without_write_solvers_every_solver_gets_it() {
        let solvers = [solver(Permission::Read), solver(Permission::Read)];

        assert_eq!(recipients(&solvers, None), solvers);
    }

    #[test]
    fn the_last_seen_message_is_the_newest_handoff_or_update() {
        let event = |kind: &str, session: &str, last: i64| events::Event {
            id: 0,
            dispute_id: "d1".into(),
            session_id: Some(session.into()),
            kind: kind.into(),
            payload: json!({ "last_message_id": last }),
            created_at: 0,
        };
        let history = [
            event(HANDOFF_EVENT, "s1", 7),
            event(UPDATE_EVENT, "s1", 12),
            event("brief", "s1", 99),
            event(UPDATE_EVENT, "s2", 50),
        ];

        assert_eq!(last_seen(&history, "s1"), 12);
        assert_eq!(last_seen(&history, "s3"), 0);
    }
}
