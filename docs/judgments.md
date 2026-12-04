# Judgments: the Jev question set

This document is the contract between Serbero and Jev: the state Serbero
sends, the questions it asks, how answers become facts, and the decision
table that turns facts into actions. Question set version: **`qs-1`**.

Serbero makes two kinds of Jev request:

| Request | When | Purpose |
|---|---|---|
| **Turn** | After every settled turn (see [spec.md §7.3](spec.md#73-turn-loop)) | Update the case facts and classify the latest messages |
| **Brief** | Once, when the session hands off or starts a self-resolution path | Select quotes and rate the evidence for the solver |

The question set is written once in Serbero's provider-neutral types
([spec.md §5.2](spec.md#52-judge-providers)). The JSON in this document is its
canonical serialization, which is also what the `typesafe` adapter sends to Jev
(`POST https://api.typesafe.ai/v1/systemone`, with the pinned `[judge].model`). Other
adapters translate it to their own format.

## 1. State

The state is JSON built by code from the `sessions` and `messages` tables. It
never contains pubkeys, event ids, or anything a party did not write, apart
from the order facts below.

```json
{
  "roles": {
    "buyer": "Pays the fiat money to the seller outside Mostro, then waits for the bitcoin.",
    "seller": "Has bitcoin locked in Mostro escrow and must confirm the fiat arrived before the trade can finish.",
    "serbero": "Automated assistant that asks both parties questions for the human solver. It cannot move funds or decide the dispute."
  },
  "order": {
    "fiat_amount": "50000",
    "fiat_code": "ARS",
    "payment_method": "Mercado Pago",
    "dispute_opened_by": "seller"
  },
  "transcript": [
    { "id": "m1", "from": "serbero", "to": "buyer",  "text": "…" },
    { "id": "m2", "from": "serbero", "to": "seller", "text": "…" },
    { "id": "m3", "from": "seller", "text": "hola, no me ha llegado el dinero" },
    { "id": "m4", "from": "buyer",  "text": "ya envié el pago a las 14:10", "attachments": 1 }
  ],
  "latest": {
    "buyer":  ["m4"],
    "seller": []
  }
}
```

- `transcript` holds the whole session in order. Serbero's own messages are
  included, so Jev can tell which question a party is answering.
- `latest.<party>` lists the ids of the party's messages since Serbero last
  wrote to them. Per-message questions look only at these.
- Message text is truncated at `max_message_chars`. Attachments are counted,
  never sent.
- Nostr identifiers are replaced with `[redacted]` even inside party text,
  in case a party pastes one: any 64-character hex word (a key or event id)
  and any word that parses as NIP-19 (`npub`, `nsec`, `note`, `nprofile`,
  `nevent`, `naddr`), whether or not it belongs to this session.
- Order facts Serbero does not know (the order event could not be fetched, or
  Mostro published the initiator as `unknown`) are left out, never guessed.
- Message ids are the only link between answers and text. Party text never
  appears in instructions or criteria, so it cannot change a question.

## 2. Turn request

All questions run in parallel in one request. Per-party questions for a party
with an empty `latest` list are omitted.

### 2.1 Case facts (whole transcript)

```json
{
  "buyer_payment": {
    "type": "choice",
    "instructions": "Across the whole `transcript`, what has the buyer said about sending the fiat payment for this order?",
    "criteria": {
      "says_sent": "The buyer states they already sent or completed the fiat payment.",
      "says_not_sent": "The buyer states they have not sent the payment, or not yet.",
      "not_stated": "The buyer has not said either way, or their messages are too vague to tell."
    }
  },
  "buyer_details": {
    "type": "noul",
    "instructions": "Has the buyer given at least one concrete, checkable detail about the fiat payment they say they sent, such as the time, the exact amount, a transaction reference, the account or app used, or a receipt attached to their message?",
    "criteria": {
      "true": "At least one specific detail about the transfer is present in the buyer's messages.",
      "false": "The buyer only claims to have paid, or has given no payment details."
    }
  },
  "seller_receipt": {
    "type": "choice",
    "instructions": "Across the whole `transcript`, what has the seller said about receiving the fiat payment for this order?",
    "criteria": {
      "says_received": "The seller states the full fiat payment arrived in their account and raises no problem with it.",
      "says_received_with_problem": "The seller states a payment arrived but objects to it, for example a different amount, a sender other than the buyer, or a payment later reversed or charged back.",
      "says_not_received": "The seller states the fiat payment has not arrived.",
      "not_stated": "The seller has not said either way, or their messages are too vague to tell."
    }
  },
  "seller_checked": {
    "type": "noul",
    "instructions": "Does the seller say they checked the account or app where the payment should arrive?",
    "criteria": {
      "true": "The seller describes having looked at their bank account, app, or statement for this payment.",
      "false": "The seller has not said they checked."
    }
  },
  "claims_conflict": {
    "type": "noul",
    "instructions": "Do the buyer and the seller make factual claims about the payment that cannot both be true?",
    "criteria": {
      "true": "For example, the buyer says the payment was sent and completed while the seller says nothing arrived in the account.",
      "false": "Their accounts are compatible, or at least one party has not made a claim yet."
    }
  },
  "fraud_signal": {
    "type": "noul",
    "instructions": "Does anything in the `transcript` suggest deliberate bad faith by either party?",
    "criteria": {
      "true": "Signs such as an admitted or described altered receipt, a payment from a third party's account, a reversed or charged-back payment, asking to move the conversation or the trade to another app or contact (for example a Telegram or WhatsApp username, or a phone number), pointing to a supposed Mostro support or administrator outside this chat, requests for passwords, seed words or private keys, or threats.",
      "false": "Nothing beyond an ordinary disagreement or delay."
    }
  },
  "dispute_topic": {
    "type": "choice",
    "instructions": "What is this dispute mainly about, based on the `transcript`?",
    "criteria": {
      "payment_not_confirmed": "Whether the fiat payment was sent or received.",
      "wrong_amount": "The fiat payment arrived but for a different amount.",
      "wrong_account_or_method": "The payment was sent to a different account, person, or payment method than agreed.",
      "counterpart_unresponsive": "One party stopped answering during the trade.",
      "technical_problem": "An app, wallet, invoice, or Lightning problem rather than a payment disagreement.",
      "other": "Something else.",
      "not_yet_clear": "The parties have not said enough to tell."
    }
  }
}
```

### 2.2 Per-party questions (latest messages)

Asked once for each party with new messages, with `<party>` replaced by
`buyer` or `seller`.

```json
{
  "<party>_message_kind": {
    "type": "choice",
    "instructions": "Look only at the <party>'s messages listed in `latest.<party>`. What are they mainly doing?",
    "criteria": {
      "answers": "Giving information about the trade or the payment.",
      "greeting": "Only greeting, saying hello, or calling for attention.",
      "asks_language": "Asking whether Serbero speaks a particular language, or asking to switch language.",
      "not_understood": "Saying they do not understand the question or the situation.",
      "asks_next_step": "Asking what they should do or what happens next.",
      "other": "Anything else."
    }
  },
  "<party>_language": {
    "type": "choice",
    "instructions": "Which language does the <party> want to be addressed in? Use the language they write in, unless they explicitly ask for another one.",
    "criteria": {
      "en": "English",
      "es": "Spanish",
      "pt": "Portuguese",
      "other": "Another language",
      "unknown": "The messages are too short or mixed to tell."
    }
  },
  "<party>_wants_human": {
    "type": "noul",
    "instructions": "In the messages listed in `latest.<party>`, does the <party> explicitly ask to talk to a human person, a solver, an administrator, or support staff instead of the automated assistant?",
    "criteria": {
      "true": "A direct request for a person, such as 'I want a human' or 'let me talk to someone from support'.",
      "false": "No such request. Impatience or frustration alone is not a request."
    }
  }
}
```

The `<party>_language` options are generated from `[mediation].languages`,
each described by the English name in its catalog file
([spec.md §7.7](spec.md#77-languages)), so enabling a language adds it to the
question. The three languages above are the initial ones.

While the session is `guiding`, one more question is asked for each party with
new messages:

```json
{
  "<party>_rejects_path": {
    "type": "noul",
    "instructions": "In the messages listed in `latest.<party>`, does the <party> reject the way forward Serbero described, or deny what the other party reported?",
    "criteria": {
      "true": "For example, the buyer says they never got the bitcoin and disagrees, the seller says the payment did not actually arrive, or a party refuses to cancel.",
      "false": "The party agrees, asks a practical question, or says nothing against it."
    }
  }
}
```

### 2.3 Size

A turn request with a 20-message transcript is about 2,000–3,000 input tokens.
With the configured caps, the largest possible request stays far below the
64k context.

## 3. From answers to facts

Code converts raw answers into a `Facts` struct. For a `choice`, Serbero uses
the probability of the specific option it cares about, not just the winner,
as a share of the choice's total (an accepted distribution may sum to up to
1.01).

| Fact | Known when | Otherwise |
|---|---|---|
| `buyer_sent` | `P(says_sent) ≥ fact` | — |
| `buyer_not_sent` | `P(says_not_sent) ≥ fact` | — |
| `buyer_not_sent_for_guide` | `P(says_not_sent) ≥ guide` | — |
| `buyer_payment_unknown` | neither of the above | ask the buyer |
| `buyer_has_details` | `noul ≥ fact` | ask for details if `buyer_sent` |
| `seller_received` | `P(says_received) ≥ fact` | — |
| `seller_received_for_guide` | `P(says_received) ≥ guide` | — |
| `seller_not_received` | `P(says_not_received) ≥ fact` | — |
| `seller_receipt_unknown` | neither of the above, and not `outside_scope` | ask the seller |
| `seller_has_checked` | `noul ≥ fact` | ask to check if `seller_not_received` |
| `conflict` | `noul ≥ conflict` | — |
| `fraud` | `noul ≥ fraud` | — |
| `wants_human(p)` | `noul ≥ human_request` | — |
| `rejects_path(p)` | `noul ≥ conflict` (only while `guiding`) | — |
| `outside_scope` | `P(topic ∈ {wrong_amount, wrong_account_or_method, technical_problem, other}) ≥ outside_scope`, or `P(says_received_with_problem) ≥ outside_scope` | — |
| `language(p)` | winner ∈ `languages` and `P ≥ 0.7` | keep the current language |
| `message_kind(p)` | winner, if Serbero's computed `confidence ≥ 0.5` | treat as `answers` |

### Threshold rationale

| Threshold | Default | Cost of a false positive | Cost of a false negative |
|---|---|---|---|
| `guide` | 0.90 | A party is told about an option based on a statement they did not make | One more question, or a handoff |
| `fact` | 0.80 | Acting on a claim not made (wrong question or early handoff) | One more question |
| `human_request` | 0.80 | An early handoff to a human | The party asks again |
| `fraud` | 0.60 | A human looks at an honest case | A scam continues in automated mediation |
| `conflict` | 0.75 | A human sees a case a question could have clarified | One more round |
| `outside_scope` | 0.80 | A human handles a simple case | Serbero asks payment questions that do not fit |

`fact` and `guide` must be above 0.5 (config validation enforces it), so two
options of the same choice can never both be known.

Every false positive leads to a human, never to a fund action. Defaults are
starting points and are calibrated separately for each provider and model; [evaluation.md](evaluation.md) describes how to calibrate them.

## 4. Decision table

`policy::decide(session, facts, config) -> Action` is a pure function. Rows are
checked in order and the first match wins.

| # | Condition | Action |
|---|---|---|
| 1 | `wants_human(buyer)` or `wants_human(seller)` | `Handoff(human_requested)` |
| 2 | `fraud` | `Handoff(fraud_signal)` |
| 3 | `outside_scope` | `Handoff(outside_scope)` |
| 4 | State is `guiding` and `rejects_path(buyer)` or `rejects_path(seller)` | `Handoff(self_resolution_stalled)` |
| 5 | State is `guiding` | `Wait` (resolution or `self_resolution_timeout` ends it) |
| 6 | `seller_received_for_guide` | `Guide(PaymentArrived)` if both parties' languages are validated ([spec.md §7.7](spec.md#77-languages)); otherwise the facts are gathered (see row 12) |
| 7 | `buyer_not_sent_for_guide` | `Guide(PaymentNotSent)` if both parties' languages are validated; otherwise the facts are gathered (see row 12) |
| 8 | `buyer_sent` and `seller_not_received` and `conflict` and details and check already asked (or known) | `Handoff(conflicting_claims)` |
| 9 | either party's rounds `≥ max_rounds` | `Handoff(round_limit)` |
| 10 | Next questions (§4.1) produce at least one question template (`ask_*`) | `Ask { … }` with every template §4.1 picked |
| 11 | A needed fact is still unknown after both of its variants were sent | `Handoff(uncertain)` |
| 12 | Both payment facts are known | The facts are gathered: `Hold` once both parties wrote, `Wait` if the session already holds, `Handoff(facts_gathered)` if `handoff_grace` is zero; while a party has not written yet, go on to row 13 |
| 13 | Otherwise | `Ask { … }` with the courtesy templates §4.1 picked (`thanks_waiting`, `what_happens_next`) if any, not a round; else `Wait` (the response timeout covers silence) |

**Facts gathered** (rows 6, 7 and 12 when no guidance applies): the handoff
waits for both parties and for a grace period, so a dispute the parties can
finish themselves is not sent to a human first
([spec.md §7.6](spec.md#76-handoff-reasons)).

- A party who never wrote is awaited: the party who did is thanked
  (row 13), and the response timers cover the silent one (`reminder`, then
  `unresponsive`).
- Once both wrote, `Hold` sends both parties `hold_notice` and starts
  `handoff_grace`. Rows 1 to 3 still hand off at once during the hold; the
  rows that found the facts gathered return `Wait`.
- `handoff_grace` over without a resolution: `Handoff(facts_gathered)` from
  the timer (§4.2). The dispute resolved meanwhile: the session closes as
  self-resolved.
- A later turn that asks a fact question (row 10, after a retraction, say)
  ends the hold: the facts are no longer gathered, so its deadline no longer
  applies. A new hold, with a new notice, starts once they are gathered
  again.

Row 10 needs a question, not only `thanks_waiting` or `what_happens_next`:
those ask nothing, so no response timer would run, and a session whose facts
are all known would wait for a message instead of holding (row 12), whose
timer ends it. Courtesy templates are still sent in row 13, when the
session goes on waiting for the other party.

The policy is `policy::decide` in `src/policy/mod.rs`; it takes the §4.1
templates as input, so each row is tested on its own.

### 4.1 Next question for each party

Serbero only writes to a party who wrote in this turn, or to a party whose
needed question changed and who has no question outstanding.

1. **Message kind first.**
   - **Language resend.** When this turn changed the party's language and the
     party did not answer (`asks_language`, `not_understood`, `greeting` or
     `other`), send the last template again in the new language; after a
     `reminder`, which only points at the unanswered question, send that
     question instead. A party who writes "no entiendo" after an English
     question most likely could not read it, nor the English `intro`, so the
     resend starts with `intro` when Serbero has sent the party nothing in the
     new language yet ([messages.md](messages.md)). This is the only allowed
     repeat, and it does not count as a round.
   - `not_understood`: send the `_simple` variant of the last question.
   - `asks_next_step`: send `what_happens_next` (once per party), then continue
     to step 2.
   - `greeting` / `other`: continue to step 2; the needed question is sent as
     its `_simple` variant if the normal one was already sent.
2. **Needed fact.**

   | Party | Fact state | Template |
   |---|---|---|
   | buyer | payment unknown | `ask_buyer_sent`, then `ask_buyer_sent_simple` |
   | buyer | `buyer_sent`, no details | `ask_buyer_details` |
   | seller | receipt unknown | `ask_seller_received`, then `ask_seller_received_simple` |
   | seller | `seller_not_received`, not checked | `ask_seller_check_account` |
   | either | nothing needed | `thanks_waiting` (once per party) |

3. **Nothing fits.** A party who wrote and gets no template from the steps
   above (its questions were all used, a fact is still needed from it) while
   the other party owes an answer, to a question outstanding or to one picked
   for it in this same turn, is sent `waiting_other_party`,
   once per party. It says the other party is awaited and that the case goes
   to a person if they stay silent, so nobody writes into silence; it is not
   a round, and it is not sent when the other party owes nothing, nor when
   the party's own payment fact is still unknown after both of its questions
   (that session hands off as `uncertain`, §4 row 11).
4. **Never repeat.** A template already sent to a party (in any language) is
   never sent to that party again, except for the language rule above. If the
   needed template was already used, fall through the table.

Two clarifications, as implemented in `src/policy/next.rs`:

- `thanks_waiting` tells the party nothing more is needed, so it is sent only
  when no fact is needed from that party. A fact still unknown after all of
  its questions were used gets no template; the decision table then hands
  off with `uncertain` (§4 row 11).
- The language resend happens only when this turn changed the party's
  language. Otherwise it would repeat the same text in the same language, and
  the turn continues normally. A party who answers (`answers`,
  `asks_next_step`) in a new language gets the next step in that language
  instead of the answered question again.

Rounds are counted per party: a turn that sends a party a question template,
other than a language resend, counts one round for that party
(`NextQuestions::asks`). Row 9 hands off when either party reaches
`max_rounds`, so a party who answers quickly never uses up the rounds of the
other one. The session total (`rounds`), one per turn that asks anyone, is
kept for the brief and the final report.

### 4.2 Timers

| Timer | Action |
|---|---|
| `response_timeout` after a question with no reply from that party | Send `reminder` (once per party) |
| `response_timeout` after the reminder | `Handoff(unresponsive)` |
| Party sends more than `max_messages_per_turn` twice | `Handoff(flood)` |
| `handoff_grace` after a `Hold` without the dispute resolving | `Handoff(facts_gathered)` |
| `self_resolution_timeout` after a `Guide` without the dispute resolving | `Handoff(self_resolution_stalled)` |

Timers never call Jev. They are pure functions in `src/policy/timers.rs`:

- The reminder is sent once per party per session. A later question left
  unanswered hands off with `unresponsive` at its own `response_timeout`.
- While guiding, no question awaits an answer, so only
  `self_resolution_timeout` applies.
- A held session keeps its response timers (a reminder may still go out),
  and `handoff_grace` wins over them when both fall due.
- A reply is a party message stored after the question, in arrival order;
  the timestamp the party's client set is not used.
- "Twice" for `flood` is `FLOOD_STRIKES = 2` turns over the limit. A turn's
  messages are those stored after the last judged turn or strike, so a
  message is counted once, even while guiding, when Serbero sends nothing
  in between.
- The timer task starts one tick after the chat subscriptions were resumed,
  so replies relays replay after a restart are stored before any reminder or
  handoff. A session whose channels cannot be reopened is logged and skipped;
  the others still resume. A live session whose chat cannot be opened is
  never timed: no reply could reach it, so it is handed off as
  `opening_failed`. Each tick also resends what did not reach its
  recipient: a brief (`brief_pending`, reusing the brief already judged
  for it, sent only to the solvers who did not get all of it), the handoff notice to each party on its own, guidance (not
  within 2 minutes of the handoff or guidance, which may still be sending
  them), a takeover's brief (its session is superseded, so it is found by
  its pending event; not within 2 minutes of the takeover), and a resolved
  dispute's closing. A brief whose send is still in progress, however long
  it takes, is skipped rather than resent or waited for: each sender claims
  the brief's `brief_pending` id for the whole send (`src/mediation/in_flight.rs`).
  Claims live in memory, so a send cut short by a stop is retried after
  restart.
- A `flood` handoff shows the solvers the last judged turn's reading; the
  flooding turn itself is not judged.
- A turn whose session was handed off or ended while the judge worked is
  dropped. Questions, reminders and guidance are only ever sent while
  Serbero mediates; after a handoff only the notice goes out.

## 5. Brief request

Sent once, when the action is `Handoff` or `Guide`, on the same
state as the last turn. Options are message ids from `transcript` plus `none`,
so every quote in the brief is a message a party actually wrote. Options are
limited to the relevant party's messages, at most the newest 100 of them (so a
long session stays below provider option limits); criteria are `null` because
the text lives in the state.

```json
{
  "quote_buyer_payment": {
    "type": "choice",
    "instructions": "Which message in `transcript` is the buyer's clearest statement about whether they sent the fiat payment?",
    "criteria": { "m4": null, "m7": null, "none": "No buyer message addresses this." }
  },
  "quote_buyer_details": {
    "type": "choice",
    "instructions": "Which message in `transcript` contains the buyer's most specific payment details?",
    "criteria": { "m4": null, "m7": null, "none": "No buyer message contains payment details." }
  },
  "quote_seller_receipt": {
    "type": "choice",
    "instructions": "Which message in `transcript` is the seller's clearest statement about whether the fiat payment arrived?",
    "criteria": { "m3": null, "m6": null, "none": "No seller message addresses this." }
  },
  "quote_concern": {
    "type": "choice",
    "instructions": "Which message in `transcript` is the strongest sign of bad faith, contradiction, or a problem a human should read first?",
    "criteria": { "m3": null, "m4": null, "m6": null, "m7": null, "none": "Nothing stands out." }
  },
  "evidence_balance": {
    "type": "score",
    "instructions": "Considering only what the parties wrote in `transcript`, how strongly does the conversation indicate that the buyer actually sent the fiat payment?",
    "criteria": [
      "The buyer says they did not pay, or the conversation clearly indicates no payment was made.",
      "The buyer's claim to have paid is vague or contradicted and unsupported by details.",
      "There is not enough information to lean either way.",
      "The buyer gives specific, consistent payment details, but the seller has not confirmed receipt.",
      "The seller confirms the payment arrived."
    ]
  }
}
```

A quote is included in the brief only if its option is not `none` and
`P ≥ fact`. `evidence_balance` is shown to the solver as an advisory number
with its distribution, labelled as a reading of the conversation and not a
verdict. It is never shown to the parties.

## 6. Versioning

- The question set is defined in `src/judge/questions.rs` in provider-neutral
  types and serialized to the JSON above. The `<party>_language` options are
  generated from `[mediation].languages`; the `en`, `es` and `pt` entries shown
  are the initial set. A test compares the code with the JSON blocks of §2.1
  and §2.2 of this document, so the two cannot drift apart.
- Every evaluation stores the question-set identifier:
  `QUESTION_SET_VERSION`, a dash, and the first 8 hex characters of the
  SHA-256 of the full set's canonical JSON (every question of §2.1 and §2.2,
  for both parties), for example `qs-1-1e7ce156` with `en`, `es` and `pt`.
  Each turn sends a subset of the full set under the full set's identifier.
  The rendered questions include the options generated from
  `[mediation].languages`, so enabling a language changes the identifier even
  though the version is unchanged; the order of the languages does not, since
  options are rendered keyed by code. Recorded answers and evaluation reports
  are keyed by this identifier and are never reused across language sets.
- The brief request (§5) has its own identifier, computed the same way over
  its fixed text: the instructions, the `none` descriptions and the
  `evidence_balance` levels, since its other options are the transcript's
  message ids. It is stored with every brief evaluation.
- A snapshot test lists every released version with its hash for `en`, `es`
  and `pt`, fixed in the test so that adding a catalog changes neither the
  snapshot nor the comparison with this document. The brief has its own
  snapshot, and a test compares it with §5 for the example transcript there. Changing any instruction, option, or criterion fails the test
  until the version is bumped, a line is added for it, and the golden set is
  re-run ([evaluation.md](evaluation.md)).
- Thresholds live in config, per provider and model, and are not part of the
  version. Their values are
  logged with each evaluation's action.
