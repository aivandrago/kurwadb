# kurwa ui: your AI's memory, on your own machine

`kurwa ui` opens a page with what you and your AI know: a tree of topics, facts on it, and your Markdown notes. The same
program is an MCP server, so Claude Code or another AI searches the same memory. Everything is kept in one KurwaDB store
on this machine. There is no account and no server elsewhere.

```sh
kurwa ui --folder ~/notes          # opens http://127.0.0.1:7717
claude mcp add --transport http --scope user memory http://127.0.0.1:7717/mcp
```

The page **Connect an AI** has the lines for Codex, Gemini CLI, VS Code and Claude Desktop (which starts a command:
`kurwa ui --stdio`). A web chat such as ChatGPT cannot reach an address on your machine.

It is one file with everything in it; nothing else has to be installed. macOS or Linux. `kurwa ui --help` lists the
options.

## How it works

* **Facts.** One you add counts at once. One an AI writes is *proposed*: the search finds it, marked as not confirmed,
  and it waits for you under **To review**. An AI cannot change or retire a confirmed fact; it can only ask.
* **Said already?** The same text on a topic is kept once. For other words the program shows up to three facts that share
  the most words with the new one, to the AI that proposes it and to you under **To review** (ADR 0022). It only shows
  them: "kept for 14 days" and "kept for 30 days" are close and are two facts.
* **Claims.** A fact can also say *who said it*, *what it rests on* and *when it was true*
  (ADR 0021 in `docs/adr`). A quote is taken only if it is in the note word for word, so an AI cannot
  make up a source. When the note changes and no longer says it, or a fact it rests on goes, the fact is marked *in
  doubt* and waits for you; the same when nobody confirmed it for a year. In a note, select a sentence and choose *Make a
  fact from the selection*. That a quote really supports the fact is for you to judge: only its presence is checked.
* **The past.** When something changes, the old fact stays with its days: *As it was on* in the search, or `at` for an
  AI, finds what was true then. *It was never true* takes a fact out of the past too.
* **Notes.** Markdown and text files are read from the folders you connect and read again within 15 seconds of a change.
  The files are never written. Links, hidden folders and files over 2 MB are left out.
* **Search** is by words, in Russian and English, in any of their forms («бэкап» finds «бэкапы»). With the multilingual
  model it is also by meaning and across languages, so a Russian question can find an English note. The model is
  [potion-multilingual-128M](https://huggingface.co/minishlab/potion-multilingual-128M) (MIT licence, 101 languages):
  `kurwa ui --get-model`, or *Fetch the model* under **Folders**, fetches its 530 MB once from huggingface.co and checks
  them. It runs inside `kurwa ui`; your notes are not sent anywhere. It is a small, fast model: it helps, and it
  still misses. On 50 Russian questions to 361 mixed notes, mostly English, the right note was among the first ten for 37
  with the model and for 26 without it; among the first three for 27 and 21.
* **Sharing.** *Share…* on a topic saves its confirmed facts, and those of the topics under it, as one file, with who said
  them and since when, but not what they rest on. Brought in
  elsewhere, every fact waits for that person's review.
* **Connectors.** Knowledge that somebody publishes for a problem, as one signed file (ADR 0024). Under **Connectors**
  you see what a file holds before you connect it. It stays on a shelf of its own: the search shows it after your own
  facts, with its publisher's name, and removing it leaves your facts as they were. *Make it mine* copies one item; when
  its publisher changes it or takes it back, you are asked. Nothing in a file is ever run. The signature shows that
  nobody changed the file, not that its publisher is right.
* **Publishing.** *Publish…* on a topic makes such a file. It first shows everything that would leave your machine: each
  fact, the names in them, and of your notes only the quoted sentences. Nothing is sent anywhere.
  `kurwa connector check <file>` checks a file in the terminal.

| MCP tool | What it does |
|---|---|
| `search_memory` | the best facts and note parts within a token budget, after the facts marked "always give it" |
| `read_note`, `list_topics` | a whole note; the tree |
| `remember`, `update_fact`, `forget_fact` | proposals for the person |

## What to know about safety

* It listens on 127.0.0.1 only and refuses requests of other web sites (the Host, Origin and content type are checked).
  There is no password: any program running on this machine can use it.
* What an AI reads here goes to that AI's provider.
* Text shaped like a key, token or password is refused in a fact and masked in a note. This is a safety net, not a
  guarantee: keep secrets out of the folders you connect.
* The store is not encrypted; use the disk's encryption. *Delete for good* removes a fact's text from the store's files;
  your own backups are yours to clean.

## Code

`src/memory.rs` topics, facts, folders, search · `src/claim.rs` who, on what, when · `src/connector.rs` the format
of a connector and its check · `src/shelf.rs` what connectors bring · `src/publish.rs` makes one · `src/mcp.rs` the tools (their
descriptions: `src/tools.json`) · `src/model.rs` fetches the model · `src/server.rs` the page's API ·
`web/knowledge-tree.js` dop's own tree with a small patch (`scripts/vendor.sh` takes a newer one) · `web/app.js` the page
around it. The files of `web/` are built into the program; the browser runs them, there is no other JavaScript.

```sh
cargo test -p kurwa-ui
KURWA=target/release/kurwa PLAYWRIGHT=<playwright-core> node ui/test/page.browser.js    # Node.js only for this test
ui/scripts/package.sh <kurwa binary> <platform-arch> <out dir>                          # one archive for a machine
```
