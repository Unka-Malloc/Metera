# Agent-side read path: through ACOP

`acop-usage-source` is the acquisition adapter for agent stores. It
reads sessions **through ACOP** — the codec owns session discovery
(`store::scan`, `roots_of`) and declares the `TranscriptUsage` spec:
which history root holds counters, which record shape carries them and
which fields mean input, cached input, output and total tokens.

The adapter applies that declaration to the persisted lines and emits
`metera.usage-observation.v1` payloads the host pushes through its own
`SourceBinding`. Source epoch, scope and observation ids are the
transport's facts; the store's facts stop at the counter object.

## Invariants

- **Read-only.** It opens session files and never writes the store,
  carries no ledger and opens no connection.
- **Declared, never guessed.** A record the discriminator does not
  match is skipped; a counter field the record does not report stays
  absent — never zero, never `Quality::Reported` on a guess.
- **No per-agent knowledge.** Adding an agent is adding a codec; this
  crate changes only if the canonical spec itself changes.
- **Container stores read through the codec.** Sessions whose
  `SessionRef.key` names a database row go through `decode_session`;
  each canonical `meta` record's `{subtype, data}` is rewrapped as
  `{type, payload}` so the spec's raw-record paths still resolve.
  Undecodable input surfaces as `skipped_lines`, never as "no usage".
- **Temporality is declared.** `TranscriptUsage.temporality` says
  whether counters are per-record deltas or a running series — the
  adapter never guesses which shape a field is.
- **`includes` is set on shared subsets**: cached input inside input,
  input and output inside a reported total — so a total is never summed
  with its own parts.
- **A read resumes from a persisted checkpoint.** The source accepts a
  `ReadCheckpoint` (byte offset, store-line ordinal, full-prefix SHA-256) and
  verifies every consumed byte before seeking there instead of reopening at
  byte zero — so a same-length edit anywhere in the settled region is
  detected, not only one near the offset. `agent-statistics` persists the
  checkpoint per `(source_ref, session, source_epoch)` in the journal metadata
  table after a successful settle, so two sources reading a session with the
  same id and epoch never share a position. A changed prefix is reported as
  `rescanned` and replayed from the start rather than inventing an increment.
- **One pathological line cannot cut off the tail.** `MAX_LINE_BYTES` is the
  default ceiling on a line's content bytes, excluding the trailing delimiter:
  8 MiB. A deployment with a legitimate larger record raises it through
  `TranscriptSourceConfig` (`TranscriptSource::of_with_config`), up to
  `MAX_CONFIGURABLE_LINE_BYTES` (64 MiB); zero and values above that bound are
  refused at construction, so an unbounded setting cannot reach the read loop.
  Content of exactly the configured ceiling plus its `\n` settles; one byte
  more is drained once and counted in `oversized_lines`; a complete line is
  never drained. The healthy tail behind a refused line still settles. There is
  no session-wide byte ceiling.
- **The host may name the measurement.** A payload's observation id is
  its line position inside the store. When the same call also arrives
  from a gateway forward, the host binds both reports with one
  host-issued measurement reference (`collect_transcript_session_measured`
  in `agent-statistics`); the store never carries that identity.

## What it is not

Not a replacement for `token-usage-detector` (that crate keeps the
collection protocol and the binding/refusal boundary — this adapter
produces payloads for it), and not a parallel store adapter (the codec
remains the only authority on where sessions live and what their
records mean).
