//! The memory by its own functions: facts and claims, folders, sharing, the model, and what an AI gets over MCP.

mod common;

use std::fs;

use common::{ai, claim, world, Tool, World};
use kurwa_ui::claim::day;
use kurwa_ui::markdown::parse;
use kurwa_ui::mcp::handle;
use kurwa_ui::memory::{By, Edit, Memory, Search, Sum};
use kurwa_ui::secrets::mask;
use serde_json::json;

fn edit(text: &str) -> Edit {
    Edit { text: Some(text.into()), ..Default::default() }
}

#[test]
fn russian_and_english_word_forms_are_found() {
    let w = &mut world();
    w.say("Бэкапы базы лежат на втором сервере");
    w.say("The office door code changes monthly");
    w.say("Отпуск согласует Марина");
    for (q, want) in [("где бэкап?", "Бэкапы"), ("на каких серверах база", "Бэкапы"), ("doors", "door code"), ("кто согласовал отпуска", "Марина")] {
        assert!(w.find(q)[0].contains(want), "{q}");
    }
    assert!(w.find("что это").is_empty());
}

#[test]
fn an_ai_proposes_a_person_decides() {
    let w = &mut world();
    let a = w.say("Deploys happen on Tuesday");
    let m = &mut w.mem;
    let p = m.edit(a, edit("Deploys happen on Thursday"), &ai()).unwrap();
    assert_eq!(p.status, "proposed");
    assert_eq!(m.fact(a).unwrap().text, "Deploys happen on Tuesday");
    assert_eq!(m.review().unwrap()[0].old.as_deref(), Some("Deploys happen on Tuesday"));
    m.decide(p.id, "confirm").unwrap();
    assert_eq!(m.fact(a).unwrap().status, "retired");
    assert_eq!(m.fact(p.id).unwrap().status, "confirmed");
    // it can only ask to retire it
    m.retire(p.id, &ai(), "the team stopped", None, false).unwrap();
    assert_eq!(m.fact(p.id).unwrap().status, "confirmed");
    m.decide(p.id, "reject").unwrap();
    assert!(m.fact(p.id).unwrap().ask.is_none());
    m.retire(p.id, &ai(), "", None, false).unwrap();
    m.decide(p.id, "confirm").unwrap();
    assert_eq!(m.fact(p.id).unwrap().status, "retired");
    assert!(w.find("deploys").is_empty());
    assert_eq!(w.mem.decide(p.id, "restore").unwrap().status, "confirmed");
    assert!(w.mem.s.chain_verify("memory").unwrap().ok);
}

#[test]
fn the_same_fact_is_not_kept_twice() {
    let w = &mut world();
    let p = w.propose("Backups run at night");
    let again = w.mem.add("", "backups run  at night.", false, &claim(json!({})), &ai()).unwrap();
    assert_eq!((again.item.id, again.duplicate), (p, true));
    assert_eq!(w.mem.add("", "Backups run at night", false, &claim(json!({})), &By::you()).unwrap().item.status, "confirmed");
    assert!(w.mem.review().unwrap().is_empty());
}

#[test]
fn secrets_are_refused_in_facts_and_masked_in_files() {
    let w = &mut world();
    let key = format!("ghp_{}", "a1B2".repeat(9));
    let no = claim(json!({}));
    assert!(w.mem.add("", &format!("the token is {key}"), false, &no, &By::you()).unwrap_err().msg.contains("secret"));
    assert!(w.mem.add("", "password: hunter2hunter", false, &no, &ai()).unwrap_err().msg.contains("secret"));
    fs::write(w.notes.join("a.md"), format!("# Access\nuse {key} here")).unwrap();
    assert_eq!(w.connect().1.masked, 1);
    assert!(w.mem.doc(1).unwrap().1[0].text.contains("use [masked] here"));
    assert!(!w.files_hold(&key));
}

#[test]
fn the_shapes_of_secrets() {
    let n = |t: &str| mask(t).1;
    assert_eq!(n("the token file is /etc/app/token, password rotation is due"), 0);
    assert_eq!(mask("https://anna:pa55word@example.com/x"), ("https://anna:[masked]@example.com/x".into(), 1));
    assert_eq!(mask("Authorization: Bearer abcdefghijkl.mnop and more"), ("Authorization: Bearer [masked] and more".into(), 1));
    assert_eq!(mask("API_KEY = 'abc12345def' ok"), ("API_KEY = '[masked]' ok".into(), 1));
    // no digit in the value: not a secret; but another name may follow within it
    assert_eq!(n("token: somethingelse"), 0);
    assert_eq!(n("password=something-token= abc12345"), 1);
    assert_eq!(mask(&"a -----BEGIN RSA PRIVATE_KEY-----\nxyz\n-----END RSA PRIVATE_KEY----- b".replace('_', " ")), ("a [masked] b".into(), 1));
    assert_eq!(mask(&"ключ -----BEGIN PRIVATE_KEY-----\nобрыв".replace('_', " ")), ("ключ [masked]".into(), 1));
    assert_eq!(n(&"AK_ABCDEFGHIJKLMNOP AK_ABCDEFGHIJKLMNOP".replace('_', "IA")), 2);
    assert_eq!(n("парольtoken=abcd1234"), 1);
}

#[test]
fn a_folder_is_kept_in_step_and_a_missing_one_loses_nothing() {
    let w = &mut world();
    let n = w.notes.clone();
    fs::create_dir(n.join("Работа")).unwrap();
    fs::write(n.join("one.md"), "---\nname: vpn\ndescription: how to reach the office\n---\nUse the tunnel.").unwrap();
    fs::write(n.join("Работа/two.md"), "# Релизы\n\nРелиз по вторникам.\n\n## Откат\n\nОткат делает дежурный.").unwrap();
    fs::write(w.root().join("outside.md"), "outside").unwrap();
    std::os::unix::fs::symlink(w.root().join("outside.md"), n.join("link.md")).unwrap();
    let (folder, sum) = w.connect();
    assert_eq!(sum.added, 2);
    assert_eq!(w.mem.topic("работа").unwrap().unwrap().title, "Работа");
    let o = Search { k: 10, ..Default::default() };
    assert_eq!(w.mem.search("office", &o).unwrap()[0].title.as_deref(), Some("vpn"));
    assert!(w.find("откаты")[0].contains("дежурный"));
    assert_eq!(w.mem.sync_all().unwrap(), Sum::default());
    fs::write(n.join("one.md"), "Now it is the wireguard link.").unwrap();
    assert_eq!(w.mem.sync_all().unwrap().changed, 1);
    assert!(w.find("tunnel").is_empty());
    // the folder is away
    let away = w.root().join("away");
    fs::rename(&n, &away).unwrap();
    assert_eq!(w.mem.sync_all().unwrap().removed, 0);
    assert!(w.mem.folders().unwrap()[0]["problem"].as_str().unwrap().contains("not there"));
    assert_eq!(w.find("wireguard").len(), 1);
    fs::rename(&away, &n).unwrap();
    fs::remove_file(n.join("one.md")).unwrap();
    assert_eq!(w.mem.sync_all().unwrap().removed, 1);
    for d in [w.store.clone(), w.root()] {
        assert!(w.mem.add_folder(d.to_str().unwrap(), "").unwrap_err().msg.contains("memory itself"));
    }
    assert!(w.mem.add_folder(n.to_str().unwrap(), "").unwrap_err().msg.contains("connected already"));
    assert!(w.mem.add_folder("/no/such/folder", "").unwrap_err().msg.contains("not there"));
    w.mem.remove_folder(folder.id).unwrap();
    assert!(w.find("релиз").is_empty());
}

#[test]
fn more_than_a_thousand_files_and_facts_are_all_seen() {
    let w = &mut world();
    for i in 0..1100 {
        fs::write(w.notes.join(format!("n{i}.txt")), format!("note number{i}")).unwrap();
    }
    assert_eq!(w.connect().1.added, 1100);
    fs::write(w.notes.join("n7.txt"), "changed").unwrap();
    assert_eq!(w.mem.sync_all().unwrap(), Sum { changed: 1, ..Default::default() });
    let facts: Vec<_> = (0..1100).map(|i| json!({ "topic": "", "text": format!("fact word{i}") })).collect();
    let r = w.mem.import_branch("", &json!({ "schema": "kurwa.memory/v1", "title": "Many", "topics": [], "facts": facts })).unwrap();
    assert_eq!(r["added"], 1100);
    assert_eq!(w.mem.waiting().unwrap(), 1100);
}

#[test]
fn a_branch_limits_the_search_and_goes_to_another_person_as_proposals() {
    let w = &mut world();
    let work = w.mem.topic_path("Work / Backups", "person").unwrap();
    assert_eq!(work, "work/backups");
    let no = claim(json!({}));
    w.mem.add(&work, "Restore drill is quarterly", false, &no, &By::you()).unwrap();
    w.say("Restore the piano some day");
    w.mem.add(&work, "An unconfirmed restore idea", false, &no, &ai()).unwrap();
    assert_eq!(w.mem.search("restore", &Search { topic: "work".into(), k: 10, ..Default::default() }).unwrap().len(), 2);
    assert_eq!(w.find("restore").len(), 3);
    assert!(w.mem.remove_topic("work").unwrap_err().msg.contains("under it"));
    assert!(w.mem.remove_topic(&work).unwrap_err().msg.contains("facts"));
    let file = w.mem.export_branch("work").unwrap();
    assert_eq!(file["facts"], json!([{ "topic": "backups", "text": "Restore drill is quarterly" }]));
    assert_eq!(file["topics"], json!([{ "key": "backups", "title": "Backups" }]));
    let made = file["made"].as_str().unwrap();
    assert!(made.starts_with("20") && made.ends_with('Z') && made.len() == 24, "{made}");
    let other = &mut world().mem;
    assert_eq!(other.import_branch("", &file).unwrap()["added"], 1);
    assert_eq!(other.review().unwrap()[0].item.topic, "work/backups");
    assert_eq!(other.import_branch("", &file).unwrap()["known"], 1);
    assert!(other.import_branch("", &json!({ "schema": "x" })).unwrap_err().msg.contains("not a file"));
}

#[test]
fn an_empty_topic_goes_and_its_retired_facts_go_up() {
    let w = &mut world();
    let key = w.mem.topic_path("Дом/Кухня", "person").unwrap();
    let f = w.mem.add(&key, "The tap drips", false, &claim(json!({})), &By::you()).unwrap().item.id;
    w.mem.retire(f, &By::you(), "", None, false).unwrap();
    w.mem.remove_topic(&key).unwrap();
    assert_eq!(w.mem.fact(f).unwrap().topic, "дом");
    assert_eq!(w.mem.add_topic("дом", "Кухня", "person").unwrap().key, key);
    assert_eq!(w.mem.add_topic("дом", "КУХНЯ!", "person").unwrap_err().status, 409);
}

#[test]
fn a_fact_deleted_for_good_leaves_no_text_in_the_files_and_the_rest_survives() {
    let mut w = world();
    let f = w.say("zanzibar appointment");
    w.say("keep this");
    w.mem.erase(f).unwrap();
    w.mem.s.close().unwrap();
    assert!(!w.files_hold("zanzibar"));
    let World { mem, store, dir, .. } = w;
    drop(mem);
    let again = Memory::open(&store).unwrap();
    assert_eq!(again.search("keep", &Search { k: 10, ..Default::default() }).unwrap().len(), 1);
    drop(dir);
}

#[test]
fn markdown_headings_inside_code_are_not_headings_and_long_parts_are_cut() {
    let p = parse("x.md", &format!("# T\n\n```\n# not a heading\n```\n\n## B\n\n{}", "word ".repeat(900)));
    assert_eq!(p.title, "T");
    assert!(p.parts[0].text.contains("# not a heading"));
    assert!(p.parts.len() > 3 && p.parts.iter().all(|x| x.text.len() <= 1500));
    assert_eq!(p.parts[1].heading, "T › B");
    // a long line of letters of two bytes, Windows line ends, quotes in the front matter
    let p = parse("y.md", &format!("---\r\ntitle: \"Два слова\"\r\n---\r\n{}\r\n", "ж".repeat(3000)));
    assert_eq!((p.title.as_str(), p.parts.len()), ("Два слова", 3));
    assert_eq!(parse("no title.v2.md", "x").title, "no title.v2");
    assert!(parse("empty.md", "").parts.is_empty());
}

#[test]
fn the_tools_an_ai_has() {
    let w = &mut world();
    let mut rpc = |method: &str, params| handle(&mut w.mem, &json!({ "jsonrpc": "2.0", "id": 7, "method": method, "params": params }), "AI").unwrap().unwrap();
    assert_eq!(rpc("initialize", json!({ "protocolVersion": "2025-06-18" }))["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(rpc("initialize", json!({}))["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(rpc("tools/list", json!({}))["result"]["tools"].as_array().unwrap().len(), 6);
    assert_eq!(rpc("nope", json!({}))["error"]["code"], -32601);
    assert_eq!(rpc("tools/call", json!({ "name": "nope" }))["error"]["code"], -32602);
    assert!(handle(&mut w.mem, &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }), "AI").unwrap().is_none());
    for odd in [json!(null), json!([]), json!("x"), json!({ "id": 1 })] {
        assert_eq!(handle(&mut w.mem, &odd, "AI").unwrap().unwrap()["error"]["code"], -32600);
    }
    let m = &mut w.mem;
    assert!(m.tool("remember", json!({ "text": "Релизы идут по вторникам", "topic": "Work / Releases" })).unwrap().starts_with("Proposed as F1"));
    assert!(m.tool("search_memory", json!({ "query": "когда релиз" })).unwrap().contains("[F1, not confirmed yet] (Work › Releases)"));
    assert!(m.tool("remember", json!({ "text": "password=abc12345xyz", "topic": "Secrets" })).is_err());
    assert!(m.topic("secrets").unwrap().is_none(), "no topic is made for a refused fact");
    assert!(m.tool("search_memory", json!({})).unwrap_err().contains("query is missing"));
    assert!(m.tool("update_fact", json!({ "id": "F99", "text": "x" })).is_err());
    assert!(m.tool("read_note", json!({ "id": "D1" })).is_err());
    m.add("", "Answer in Russian", true, &claim(json!({})), &By::you()).unwrap();
    assert!(m.tool("search_memory", json!({ "query": "релиз", "topic": "work" })).unwrap().contains("Always given:\n[F2] (root) Answer"));
    assert!(m.tool("list_topics", json!({})).unwrap().contains("work/releases · Releases · 0 facts, 1 proposed, 0 note parts"));
}

#[test]
fn a_claim_rests_on_a_quote_and_is_in_doubt_when_the_note_changes() {
    let w = &mut world();
    let file = w.notes.join("ops.md");
    let moved = w.notes.join("operations.md");
    fs::write(&file, "# Ops\nBackups go to the **second**\nserver every night.").unwrap();
    let (folder, _) = w.connect();
    let quote = "go to the second server every night";
    for (basis, why) in [
        (json!([{ "note": "D1", "quote": "backups run every hour" }]), "does not say that"),
        (json!([{ "note": "D1", "quote": "go" }]), "few words"),
        (json!([{ "note": "D9", "quote": quote }]), "no document"),
        (json!([{ "link": "javascript:alert(1)" }]), "http"),
        (json!([{ "link": "https://u:pw@example.com" }]), "http"),
        (json!("D1"), "a list"),
        (json!([null]), "a ground is"),
    ] {
        let e = w.mem.add("", "x y", false, &claim(json!({ "basis": basis })), &ai()).unwrap_err();
        assert!(e.msg.contains(why), "{}", e.msg);
    }
    let c = claim(json!({ "said": "Anna", "basis": [{ "note": "D1", "quote": quote }] }));
    let f = w.mem.add("", "Backups are on server two", false, &c, &By::you()).unwrap().item;
    assert_eq!(f.basis[0].ok, Some(true));
    assert!(w.mem.review().unwrap().is_empty());
    assert_eq!(w.mem.search("Anna", &Search { k: 10, ..Default::default() }).unwrap()[0].item.id, f.id);

    // renamed: the same content under another name
    fs::rename(&file, &moved).unwrap();
    w.mem.sync(&folder).unwrap();
    let x = w.mem.fact(f.id).unwrap();
    assert!(x.doubt.is_none());
    assert_eq!(w.mem.doc(x.basis[0].note.unwrap()).unwrap().0.path, "operations.md");

    fs::write(&moved, "# Ops\nBackups go to the third server.").unwrap();
    w.mem.sync(&folder).unwrap();
    let x = w.mem.fact(f.id).unwrap();
    assert!(x.doubt.unwrap().why.contains("no longer says it"));
    assert_eq!(x.status, "confirmed", "the check never retires");
    assert_eq!(w.mem.review().unwrap()[0].item.id, f.id);
    fs::write(&moved, "# Ops\nAgain: backups go to the second server every night. Yes.").unwrap();
    w.mem.sync(&folder).unwrap();
    assert!(w.mem.fact(f.id).unwrap().doubt.is_none());
    assert!(w.mem.review().unwrap().is_empty());

    // the folder is gone, the person says it still holds: no new doubt from the same ground
    w.mem.remove_folder(folder.id).unwrap();
    assert!(w.mem.fact(f.id).unwrap().doubt.is_some());
    let kept = w.mem.decide(f.id, "still").unwrap();
    assert!(kept.doubt.is_none() && kept.basis.is_empty());
    w.mem.recheck(&["D1".into(), "D2".into()]).unwrap();
    assert!(w.mem.review().unwrap().is_empty());
}

#[test]
fn a_claim_that_rests_on_a_fact_is_in_doubt_when_that_fact_goes() {
    let w = &mut world();
    let a = w.say("The database runs on the old host");
    let p = w.propose("A proposal about hosts");
    let on = |id: u64| claim(json!({ "basis": [{ "fact": format!("F{id}") }] }));
    assert!(w.mem.add("", "x y", false, &on(p), &ai()).unwrap_err().msg.contains("not a confirmed fact"));
    let b = w.mem.add("", "Its backup job runs there too", false, &on(a), &By::you()).unwrap().item.id;
    let c = w.mem.edit(a, Edit { since: Some(json!("2026-12-20")), ..edit("The database runs on the new host") }, &By::you()).unwrap();
    assert_eq!((c.from.as_deref(), c.said.as_deref(), c.status.as_str()), (Some("2026-12-20"), Some("you"), "confirmed"));
    assert_eq!(w.mem.fact(a).unwrap().to.as_deref(), Some("2026-12-20"));
    assert!(w.mem.fact(b).unwrap().doubt.unwrap().why.contains("F1"));
    w.mem.edit(b, Edit { claim: on(c.id), ..Default::default() }, &By::you()).unwrap();
    assert!(w.mem.fact(b).unwrap().doubt.is_none());
    w.mem.erase(c.id).unwrap();
    assert!(w.mem.fact(b).unwrap().doubt.is_some());
    assert!(w.mem.s.chain_verify("memory").unwrap().ok);
}

#[test]
fn what_was_true_on_a_day() {
    let w = &mut world();
    let you = By::you();
    let a = w.mem.add("", "Deploys happen on Tuesday", false, &claim(json!({ "from": "2026-01-10" })), &you).unwrap().item.id;
    let p = w.mem.edit(a, Edit { claim: claim(json!({ "from": "2026-06-01" })), ..edit("Deploys happen on Thursday") }, &ai()).unwrap().id;
    let wrong = w.mem.add("", "Deploys happen on the moon", false, &claim(json!({ "from": "2026-01-01" })), &you).unwrap().item.id;
    w.mem.decide(p, "confirm").unwrap();
    w.mem.retire(wrong, &you, "", None, true).unwrap();
    assert!(w.on("deploys", "2026-01-09").unwrap().is_empty());
    assert_eq!(w.on("deploys", "2026-05-31").unwrap(), ["Deploys happen on Tuesday"]);
    assert_eq!(w.on("deploys", "2026-06-01").unwrap(), ["Deploys happen on Thursday"]);
    assert_eq!(w.find("deploys"), ["Deploys happen on Thursday"]);
    for no in ["2026-02-30", "2026-13-01", "2026-1-1", "spring", "+026-01-01"] {
        assert!(w.on("deploys", no).unwrap_err().contains("not a day"), "{no}");
    }
    assert!(w.on("deploys", "2024-02-29").is_ok());
    assert!(w.mem.add("", "x y", false, &claim(json!({ "from": "2026-02-01", "to": "2026-01-01" })), &you).unwrap_err().msg.contains("before it begins"));
    w.mem.add("", "The gate is broken", false, &claim(json!({ "from": "2019-01-01", "to": "2020-01-01" })), &you).unwrap();
    assert!(w.find("gate").is_empty(), "what is over is not found as of today");
    assert_eq!(w.on("gate", "2019-05-05").unwrap().len(), 1);
    assert_eq!(day(0).len(), 10);
}

#[test]
fn what_nobody_confirmed_for_a_year_is_asked_about_and_a_second_voice_adds_its_ground() {
    let w = &mut world();
    let f = w.say("Marina approves vacations");
    w.mem.ahead = 400 * 86_400_000;
    assert!(w.mem.review().unwrap()[0].stale);
    w.mem.decide(f, "still").unwrap();
    assert!(w.mem.review().unwrap().is_empty());
    let link = |l: &str| claim(json!({ "basis": [{ "link": l }] }));
    let again = w.mem.add("", "Marina approves vacations", false, &link("https://example.com/hr"), &By::you()).unwrap();
    assert_eq!(again.item.id, f);
    assert_eq!(w.mem.fact(f).unwrap().basis[0].link.as_deref(), Some("https://example.com/hr"));
    w.mem.add("", "Marina approves vacations", false, &link("https://example.com/ai"), &ai()).unwrap();
    assert_eq!(w.mem.fact(f).unwrap().basis.len(), 1, "an AI does not add to what is confirmed");
}

#[test]
fn an_ai_says_who_said_it_and_what_it_rests_on_and_is_told_so() {
    let w = &mut world();
    fs::write(w.notes.join("hr.md"), "Vacations are approved by Marina.").unwrap();
    w.connect();
    let m = &mut w.mem;
    assert!(m.tool("remember", json!({ "text": "Boris approves them", "topic": "HR", "basis": [{ "note": "D1", "quote": "approved by Boris always" }] })).is_err());
    assert!(m.topic("hr").unwrap().is_none());
    m.tool("remember", json!({ "text": "Marina approves time off", "said_by": "Anna", "true_from": "2026-03-01", "basis": [{ "note": "D1", "quote": "approved by Marina" }] })).unwrap();
    let said = m.tool("search_memory", json!({ "query": "time off" })).unwrap();
    assert!(said.contains("[F2, not confirmed yet] (My memory) Marina approves time off {said by Anna; true from 2026-03-01; rests on D1 \"approved by Marina\"}"), "{said}");
    assert!(m.tool("read_note", json!({ "id": "d1" })).unwrap().contains("[D1] hr (hr.md)\n\nVacations"));
    m.tool("remember", json!({ "text": "The office likes tea" })).unwrap();
    assert!(m.tool("search_memory", json!({ "query": "tea" })).unwrap().contains("an AI's own conclusion"));
    m.decide(2, "confirm").unwrap();
    m.tool("forget_fact", json!({ "id": "F2", "why": "she left", "until": "2026-12-01" })).unwrap();
    m.decide(2, "confirm").unwrap();
    assert_eq!(m.fact(2).unwrap().to.as_deref(), Some("2026-12-01"));
    assert!(m.tool("search_memory", json!({ "query": "time off", "at": "2026-04-01" })).unwrap().contains("[F2]"));
    assert!(m.tool("search_memory", json!({ "query": "time off", "at": "spring" })).is_err());
}

#[test]
fn who_said_it_and_since_when_goes_along_with_a_shared_branch_its_grounds_do_not() {
    let w = &mut world();
    let c = claim(json!({ "said": "Anna", "from": "2026-01-01", "basis": [{ "link": "https://intranet.example/rent" }] }));
    w.mem.add("", "Rent is paid on the first", false, &c, &By::you()).unwrap();
    let mut file = w.mem.export_branch("").unwrap();
    assert_eq!(file["facts"], json!([{ "topic": "", "text": "Rent is paid on the first", "said": "Anna", "from": "2026-01-01" }]));
    file["facts"].as_array_mut().unwrap().push(json!({ "topic": "", "text": "A broken day", "from": "soon" }));
    let other = &mut world().mem;
    let sum = other.import_branch("", &file).unwrap();
    assert_eq!((&sum["added"], &sum["refused"]), (&json!(1), &json!(1)));
    assert_eq!(other.review().unwrap()[0].item.said.as_deref(), Some("Anna"));
}

#[test]
fn a_changed_number_or_a_not_is_a_new_fact_and_close_ones_are_shown() {
    let w = &mut world();
    let base = "Backups of the main customer database run every night at 02:00 on the second server and are kept there for 14 days";
    w.say(base);
    w.mem.topic_path("Work", "person").unwrap();
    // case, spaces and a full stop do not make another fact
    assert!(w.mem.add("", &format!("  {}. ", base.to_uppercase()), false, &claim(json!({})), &By::you()).unwrap().duplicate);
    // one number of twenty words: a new fact, with the old one shown
    let said = w.mem.tool("remember", json!({ "text": base.replace("14", "30"), "topic": "work" })).unwrap();
    assert!(said.starts_with("Proposed as F2.") && said.contains("forget_fact F2") && said.contains("\n[F1] Backups of the main"), "{said}");
    assert_eq!((w.say("Remote work is allowed on Fridays"), w.say("Remote work is not allowed on Fridays")), (3, 4));
    // both sides of a contradiction are found
    assert_eq!(w.find("remote work on Fridays").len(), 2);
    assert_eq!(w.find("how long are backups kept").len(), 2);
    // the person sees it too; a fact it replaces is not "close", nor is one about something else
    let r = w.mem.review().unwrap();
    assert_eq!((r.len(), r[0].item.id, r[0].close.len(), r[0].close[0].id), (1, 2, 1, 1));
    assert!(r[0].close[0].score > 0.5 && r[0].close[0].score < 1.0);
    w.mem.tool("update_fact", json!({ "id": "F1", "text": base.replace("02:00", "03:00") })).unwrap();
    let r = w.mem.review().unwrap();
    let n = r.iter().find(|x| x.item.replaces == Some(1)).unwrap();
    assert_eq!(n.close.iter().map(|c| c.id).collect::<Vec<_>>(), [2]);
    assert_eq!(w.mem.tool("remember", json!({ "text": "Marina likes tea" })).unwrap(), "Proposed as F6. It waits for the person under To review.");
    // not a retired one, and Russian forms count
    w.mem.retire(1, &By::you(), "", None, false).unwrap();
    assert!(w.mem.near(base, &[]).unwrap().iter().all(|x| x.id != 1));
    w.say("Релизы выкладывает Марина по вторникам");
    assert_eq!(w.mem.near("Марина выкладывает релиз во вторник", &[]).unwrap()[0].id, 7);
}

#[test]
fn with_the_model_a_note_in_the_other_language_is_found_also_one_that_was_there_before() {
    let mut w = world();
    let dir = w.root().join("model");
    common::tiny_model(&dir);
    fs::write(w.notes.join("ops.md"), "# Operations\nbackup every night").unwrap();
    w.connect();
    w.say("vacation in August");
    assert!(w.find("бэкапы").is_empty());
    w.mem.use_model(&dir, "tiny").unwrap();
    while w.mem.vectors().unwrap() {}
    assert!(w.find("бэкапы")[0].contains("backup every night"));
    assert_eq!(w.find("отпуск"), ["vacation in August"]);
    w.say("the door is blue");
    assert_eq!(w.find("дверь"), ["the door is blue"]);
    assert!(w.find("борщ").is_empty(), "nothing like it: nothing found");
    // what is written without the model gets its vector at the next start with it
    w.mem.s.close().unwrap();
    let World { mem, store, dir: d, notes } = w;
    drop(mem);
    let mut w = World { mem: Memory::open(&store).unwrap(), store, dir: d, notes };
    w.say("vacation list");
    w.mem.use_model(&dir, "tiny").unwrap();
    assert_eq!(w.mem.left(), 1);
    while w.mem.vectors().unwrap() {}
    assert!(w.find("отпуск").contains(&"vacation list".to_string()));
}

#[test]
fn names_are_listed_without_regard_to_case_and_accents() {
    let mut v = ["Яма", "йод", "икра", "Élan", "ель", "Ёж", "Zoo", "emu", "apple", "2 b", "Eel"];
    v.sort_by(|a, b| kurwa_ui::memory::by_name(a, b));
    assert_eq!(v, ["2 b", "apple", "Eel", "Élan", "emu", "Zoo", "Ёж", "ель", "икра", "йод", "Яма"]);
}
