# ADR 0021: Claims: who said it, what it rests on, when it was true

* **Status:** accepted (2026-12-29); step 1 built in `kurwa ui`, dop not changed yet
* **Date:** 2026-12-29
* **Builds on:** [ADR 0010](0010-temporal-facts.md) (valid time), [ADR 0014](0014-usage-feedback-ranking.md) (use as evidence).

## 1. Context

A fact has one place in a tree and one status for everybody. When it is wrong nobody can see why it was believed, and
when its source changes nothing happens to it. People do not know things that way: they know *who told them*, *what it
rests on* and *since when*, and they stop trusting a thing when its ground goes.

dop already keeps part of this (`source.by`, free-text `evidence`, `expires`, `replaces`), and rechecks old facts with a
model. The parts are not one model, and evidence is text that nothing can check.

## 2. Decision

The unit is a **claim**: a fact with three more answers. It stays one record; the engine and its file format do not change.

| question | field | rule |
|---|---|---|
| who said it | `said` | a name, or `you`. It is apart from `by`, who wrote it down. An AI that names nobody states its own conclusion, and that is shown |
| what it rests on | `basis[]` | `{note, quote}`, `{fact}` or `{link}` |
| when it was true | `from`, `to` | calendar days, `from <= day < to`; an open end is "still" |

### 2.1 Checking is done by code

* **When written:** a quote must be in the note word for word (white space, case and `*`, `_` and backticks aside); a fact it rests on
  must be confirmed and current. Otherwise the claim is refused. So an AI cannot invent a source.
* **When the ground changes:** a note that was read again, renamed or removed, or a fact that was retired, has the claims
  resting on it checked again at once. A claim none of whose checkable grounds holds is **in doubt**: it is still found,
  marked so, and waits for a person. When the ground comes back, the doubt goes by itself.
* **When time passes:** a claim that nobody and nothing confirmed for a year is asked about: still true?

What code cannot check it does not claim to: that a quote *supports* the claim is for the person who confirms it, and a
link is shown, not fetched.

### 2.2 The past is kept

* **It changed:** the new claim takes over from a day; the old one ends on that day.
* **No longer true:** it ends on a day.
* **Never true:** it is out of the past as well.

"As of a day" finds the claims that were true on that day. Of ADR 0010 this is valid time only; recording time stays in
the history and the chain. Notes have no past here: the store holds only their newest text.

### 2.3 Who decides

As before: a person's claim counts at once, an AI's is proposed. The check may put a claim in doubt or take its own doubt
back; it never confirms, changes or retires one.

## 3. dop

The same model fits dop's `Fact`: `source.by` → `said`, `evidence[]` → `basis[]` with a commit beside the quote, `expires`
→ `to`, `replaces` ends the old one. dop's recheck (SPEC §5.6.19) becomes one more kind of ground: what a system answered
and when. That is a change of dop's own store and is decided there.

## 4. Next steps, each with its test

1. **Claims with checks** in `kurwa ui` (this ADR).
2. **The same in dop**, on a copy of its facts first. Pass: every live fact is carried over and no search result is lost.
3. **Who knows what:** a map of person and topic from claims made and confirmed. The person sees and corrects their own.
   Names are plain text until then, so "Anna" and "Anna K." are two.
4. **Ask the person:** nothing found → choose who may know → ask → keep the answer as their claim. Measured with 3 to 5
   people: was it the right person, did they answer, was the answer used again. If people do not answer, stop here.
5. **Two people disagree:** both claims stand side by side until one is retired.
6. **Use as evidence:** a claim that helped or failed a task (ADR 0014).

## 5. Risks

* **A map of who knows what can become surveillance.** Only what a person said or confirmed counts, and they can remove it.
* **More fields, fewer facts.** All three answers are optional; the form shows them folded.
* **Quotes carry private text.** They stay out of a shared branch; names and dates go with it, and the page says so.
