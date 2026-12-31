# ADR 0022: Known already? The closest records of a new text

* **Status:** accepted (2026-12-30); step 1 (`alike`) built, step 2 built in `kurwa ui`, step 3 open
* **Date:** 2026-12-30
* **Builds on:** ADR 0004 (records, text index), [ADR 0019](0019-access-policies-and-atomic-operations.md) (a fixed
  catalogue of operations instead of stored procedures), [ADR 0006](0006-context-pack.md) (its dedupe is for one answer,
  not for what is kept)

## 1. Context

A memory that several AIs and people write to collects the same thing in other words. The question was whether the
store should clean, deduplicate and classify by itself, as stored procedures or background jobs.

Measured (2026-12-30, a copy of one team's memory: 838 facts, 475 live, 27 sections; 210 pairs that people
had merged, none with the same text):

| score | the other of the pair is among the 3 closest of its section | pairs above a line that flags 5% of the facts left apart |
|---|---|---|
| cosine (potion-base-8M) | 63% | 18% |
| shared words | 63% | 22% |
| shared words, rare ones weigh more | **66%** | **32%** |
| cosine and rare words, the mean | 65% | 29% |

* **Finding candidates is not the slow part.** All pairs took 46 ms (and 100 ms for the vectors); one clean-up of the
  application takes 20–197 s, presumably most of it in the model.
* **No score separates duplicates from facts on one subject.** "Pull request 231 was merged" and "pull request 246 was
  merged" are close and are two facts.
* **Cosine misleads in a language the model does not know**: unrelated Russian texts had a median of 0.93 with the
  English model (12 texts), unrelated English ones 0.33.

## 2. Decision

**The store answers, the application decides.** One read, `alike(collection, text, filters, k = 3, min = 0)`: the
records that share the most words with a text, best first, each with a score.

* The score is the weight of the shared terms over the weight of all terms of either (a weighted Jaccard index), 0 to 1;
  1 is the same set of terms. A term weighs its rarity in the collection (BM25's IDF); a term no record has is the
  rarest. Order, case, repeats, stop words and English endings do not count.
* **1 does not mean the same.** "Is allowed" and "is not allowed" have the same terms (`not` is a stop word), and so do
  "Anna reports to Boris" and "Boris reports to Anna". It means: look at this one first.
* It reads the text index only: no new data on disk, no format change, no command in the replicated log. In a cluster
  a replica answers it like any other read.
* Words only. Records with a vector are not scored by it here (§1); an application that wants meaning asks `search`.

**What the store does not do:** refuse a write for its score, merge, delete, or call a model. Merging needs the meaning,
a budget, rights, an audit trail and an undo, which the application has. No procedures of the user run in the store.

**The same text twice** is a different question with an exact answer, and there is one already: the application keeps a
hash of its normalized text in a field with a unique key (`schemaSet`), and the second writer is refused in the
transaction, also when both write at once.

## 3. Consequences

* A caller shows up to three candidates and lets the writer (an AI or a person) say "the same", "replaces it" or "new".
  About a third of the rewordings are not among the three (§1); a later clean-up still has work.
* A duplicate in another language is not found.
* A race stays: two writers can both add a rewording neither has seen. That is not an error, the clean-up finds it.

## 4. Steps

1. `alike` in the engine, the Node package and the cluster. **Built.**
2. The memory of an AI (`kurwa ui`): `remember` answers with the close facts, and the person sees them under To review.
   **Built.** Before, it took a fact with 85% of the same words for known and dropped it, also when a number had
   changed; now only the same text is.
3. dop: the check before a fact is proposed.
4. Not now: a list of close pairs kept in the background (§1: 46 ms does not need one). Worth measuring again at tens of
   thousands of records.
