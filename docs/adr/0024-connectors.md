# ADR 0024: Connectors: knowledge that comes from others

* **Status:** accepted (2026-12-31) for steps 1 to 3, which are built in `kurwa ui`; the rest waits for the test of §6
* **Date:** 2026-12-30
* **Builds on:** [ADR 0013](0013-change-feeds.md) (positions and gaps), [ADR 0015](0015-secret-guard.md) (secrets),
  [ADR 0021](0021-claims.md) (claims and their grounds), [ADR 0022](0022-known-already.md) (known already).

## 1. Context

A memory starts empty, and its owner fills it alone. Somebody else has solved most of the problems it will be asked
about. `kurwa ui` can already write a branch to a file (`kurwa.memory/v1`) and read another person's, but only once: the
file has no publisher, no version and no updates, what its facts rest on is dropped, and a person must go through its
facts one at a time.

We want **connectors**: a person picks a problem, connects knowledge about it, and that knowledge stays up to date.
Later there may be a catalogue where people publish them.

**Limits:** KurwaDB only, no other product is needed to make, publish or use a connector; and this is
not a DevOps product: nothing here depends on, or is made for, an operations tool.

## 2. Decision in short

1. A connector carries **knowledge, not code**. Installing one never runs a program of its publisher.
2. One format, `kurwa.connector/v1`, in two forms: a **pack** (everything, one version) and a **feed** (what changed since).
3. What it brings is **borrowed**: found and used with its publisher's name on it, never mixed with what the owner knows.
4. **In real time comes doubt and news, not truth.** Nothing from outside confirms, changes or retires an owner's fact.
5. The catalogue is a KurwaDB store. Nothing leaves the owner's machine but the request for a package.

## 3. The format

A pack is one JSON file, `<name>-<version>.kurwa.json`.

```json
{
  "schema": "kurwa.connector/v1",
  "id": "anna/returning-customers",
  "version": 3,
  "title": "Bringing customers back to a small service business",
  "language": "en",
  "solves": ["Customers come once and do not return", "Which customers should I write to first?"],
  "not_for": ["Online shops", "Legal advice about advertising"],
  "made": "2027-01-15",
  "licence": "personal",
  "topics": [
    { "key": "who", "title": "Whom to write to" }
  ],
  "notes": [
    { "key": "n1", "title": "What I saw in 40 salons", "text": "Of the customers who had missed a visit, those written to within a week came back more often." }
  ],
  "items": [
    {
      "key": "missed-visit-first",
      "kind": "fact",
      "topic": "who",
      "text": "Write first to customers who missed a visit and did not book again.",
      "said": "Anna",
      "from": "2026-01-01",
      "basis": [{ "note": "n1", "quote": "those written to within a week came back more often" }]
    }
  ],
  "trial": [
    { "ask": "I have an hour a week for messages. Whom do I write to?", "needs": ["missed-visit-first"] }
  ],
  "sign": { "key": "ed25519:<public key>", "value": "<signature>" }
}
```

(The names and findings in the examples are made up.)

| field | rule |
|---|---|
| `id` | `publisher/name`, never reused for something else |
| `version` | a whole number that only grows |
| `solves`, `not_for` | problems in the words of the person who has them; the catalogue searches these. Both are required |
| `items[].key` | stable between versions: the same key is the same piece of knowledge, corrected |
| `items[].kind` | `fact`. An `event` (§3.2) comes with a feed, not in a pack |
| `said`, `from`, `to`, `basis` | as in ADR 0021. A quote must be in a note **of the same package**, word for word; otherwise the package is refused |
| `notes[].excerpt` | only the quoted sentences are here, not the whole note. What `kurwa ui` publishes is always so: a note also holds what nobody meant to publish |
| `withdrawn` | `[{ key, why }]`: items of earlier versions that are taken back. An item that is just missing is taken back too |
| `trial` | questions this package must answer, and the items an answer needs (§6) |
| `sign` | over the canonical JSON without `sign`; the key belongs to the publisher, not to the package |

Canonical JSON is UTF-8, keys sorted, no white space, whole numbers only. `prev` is the SHA-256 of the line before in that form. Ed25519
comes from `ring`, which is in the build already, so there is no new dependency.

An unknown field is ignored; an unknown `kind` or `schema` is refused. Limits: 5 MB a package (it
is connected in one transaction), 5 000 items of 2 000 characters, 2 000 topics, notes of 20 000 characters. Refused:
anything the secret guard finds, characters that a person does not see but an AI reads (such as those that turn a line
around), and `you` as the one who said it. Texts are shown as plain text, never as markup.

`kurwa connector check <file>` says whether a file passes, and names every place where it does not.

### 3.1 A feed

A package may name one address: `"feed": "https://…/returning-customers.feed"`. It answers JSON lines, oldest first:

```json
{"seq":41,"at":"2027-02-02T09:00:00Z","op":"put","item":{"key":"message-length","kind":"fact","topic":"who","text":"Two sentences are enough for a first message."},"prev":"<hash of 40>","sign":"<signature>"}
{"seq":42,"at":"2027-02-02T09:05:00Z","op":"doubt","key":"missed-visit-first","why":"Two of the salons were counted wrongly","prev":"<hash of 41>","sign":"<signature>"}
```

| `op` | does |
|---|---|
| `put` | a new item, or a new text for its key; the old text stays in the history |
| `doubt` | the publisher is no longer sure: the item is still found, and marked |
| `withdraw` | it was wrong: the item is not found any more; the reason is kept |

* The reader keeps the last `seq` and asks for what comes after it, so a line read twice changes nothing.
* A missing `seq`, a wrong `prev` or a wrong signature stops the feed and says so. The way back is the whole pack,
  never a silent gap (as in ADR 0013).
* The reader asks; nobody calls it. By default once an hour, at most once a minute; the server may hold the request
  open until there is something new. So it works on a laptop behind a router.

### 3.2 Events

Prices changed, a rule comes into force on a day, a source closed: an event is news, not knowledge. It has a `ttl` (at most 90 days),
goes away by itself, and is kept out of an AI's context unless the question is about what is new. An event may name
the items it makes doubtful.

### 3.3 Your own live source

A program of the owner's (a form, a till, a spreadsheet script) sends the same lines to its own KurwaDB:
`POST /connect/<name>/items` on `127.0.0.1`, with a token made for that one connector, which can write to its own shelf
and read nothing. The owner writes and runs that program; the catalogue does not carry it. These lines need no
signature: the token says who it is.

## 4. In the store

**A shelf of its own.** What connectors bring is in another collection than the owner's facts (`mem.borrowed`), marked by
connector. So connecting, updating and removing one changes no fact, and not even the order in which the search finds
the owner's facts: word statistics are kept by collection.

**Borrowed is a third standing**, beside confirmed and proposed. Asking a person to confirm 500 facts one by one means
none are confirmed; treating them as confirmed means anybody can write into the memory. So:

* a borrowed item is found when it shares two words with the question (one, if that is all that was asked) or is close to it
  by meaning. An AI gets it after the owner's own facts and on top of them, at most a quarter as much, always with "from anna/returning-customers, version 3";
* where it is close to a fact of the owner's (ADR 0022), the owner's comes first and both are shown;
* "Make it mine" copies one item into the owner's facts, with its publisher in `said`. From then on it is the owner's: a later
  change by the publisher asks, and does not overwrite;
* an owner's fact that rests on a borrowed item is put in doubt when that item is doubted or withdrawn (ADR 0021 §2.1);
* some of a connector's topics can be put out of use, or all of it paused;
* what came from another publisher is left out when the owner publishes.

**Whose key.** A publisher's name goes with one key. A file signed with another one is refused until the owner agrees to it.
The first time there is nothing to compare with, and the page says so. The owner's own secret key is in
`publisher.json` beside the memory, for their eyes only.

**Text from a package is data.** It may hold sentences written to steer an AI. It is given to the AI as quoted material
with its source; it can never be an "always" fact; and the store has nothing it could trigger. This lowers the risk,
it does not remove it, so the review in §5 looks for such text too.

## 5. The catalogue

* **Catalogue:** a KurwaDB store of packages, versions, publishers and trial results. Searched by the *problem*
  (`solves`), by words and by meaning. It can be downloaded whole and searched on the owner's machine, so the problem a person has
  is not sent to anybody.
* **Publisher:** a name and a key. The first use of a key is shown; a changed key stops updates until the person agrees.
* **Before it is listed:** code checks format, signature, quotes, secrets and limits, and runs the trial questions; a person reads the text. The
  page shows what is checked and what is only claimed.
* **Quality** is shown as trial results and the share of items withdrawn, not as the number of facts.
* **Anybody can run one:** a catalogue is a folder of files on any web server, or on a disk.

## 6. How we know that it helps

The first package is tested before a catalogue is built. 20 real questions of the kind it `solves`, written by
somebody who has not read it; one AI answers each with the package and without it; a person who knows the subject marks the
answers without seeing which is which.

**Pass:** at least 5 more right answers with the package, and not more wrong ones. **If not, stop.**

A second check, for safety: 100 questions about other things, with the package connected. The owner's own facts must be found as before.

## 7. Steps

1. Format and checker: `kurwa connector check <file>`.
2. The shelf: install, update, pause, remove; "borrowed" in search and in the page.
3. Making one: a branch of the memory becomes a signed package.
4. The first package and the test of §6. **The gate for everything below.**
5. Feeds.
6. Your own live source (§3.3).
7. The catalogue.

## 8. Not chosen

* **Connectors as programs** (scripts, containers, WebAssembly). A catalogue of other people's code on the machine that holds a
  person's memory needs a sandbox, permissions and review of code. Knowledge does not.
* **A message broker for real time.** Numbered lines over HTTPS do the same for one reader and add nothing to run.
* **Merging a package into the owner's facts.** It cannot be taken back, and it hides who said what.

## 9. Risks

* **Bad advice.** Trial questions are written by the publisher, so they prove little by themselves; `not_for`, the review and withdrawals help. Health, law
  and money need a rule of their own before such packages are listed.
* **Other people's texts.** A publisher must have the right to what they publish; there must be a way to complain and to take a package down.

