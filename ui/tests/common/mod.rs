#![allow(dead_code)]
use std::path::{Path, PathBuf};

use kurwa_ui::claim::ClaimIn;
use kurwa_ui::mcp::handle;
use kurwa_ui::memory::{By, Folder, Memory, Search, Sum};
use serde_json::{json, Value};

pub struct World {
    pub mem: Memory,
    pub store: PathBuf,
    pub notes: PathBuf,
    pub dir: tempfile::TempDir,
}

pub fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let (store, notes) = (dir.path().join("store"), dir.path().join("notes"));
    std::fs::create_dir(&store).unwrap();
    std::fs::create_dir(&notes).unwrap();
    World { mem: Memory::open(&store).unwrap(), store, notes, dir }
}

pub fn ai() -> By {
    By::ai("AI")
}

pub fn claim(v: Value) -> ClaimIn {
    ClaimIn::of(&v)
}

impl World {
    pub fn root(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }
    /// A person's fact on the root.
    pub fn say(&mut self, text: &str) -> u64 {
        self.mem.add("", text, false, &ClaimIn::default(), &By::you()).unwrap().item.id
    }
    pub fn propose(&mut self, text: &str) -> u64 {
        self.mem.add("", text, false, &ClaimIn::default(), &ai()).unwrap().item.id
    }
    pub fn find(&self, q: &str) -> Vec<String> {
        self.mem.search(q, &Search { k: 10, ..Default::default() }).unwrap().into_iter().map(|x| x.item.text).collect()
    }
    pub fn on(&self, q: &str, day: &str) -> Result<Vec<String>, String> {
        let r = self.mem.search(q, &Search { k: 10, at: Some(json!(day)), ..Default::default() });
        r.map(|xs| xs.into_iter().map(|x| x.item.text).collect()).map_err(|e| e.msg)
    }
    pub fn connect(&mut self) -> (Folder, Sum) {
        self.mem.add_folder(self.notes.to_str().unwrap(), "").unwrap()
    }
    pub fn files_hold(&self, text: &str) -> bool {
        std::fs::read_dir(&self.store).unwrap().any(|f| std::fs::read(f.unwrap().path()).unwrap().windows(text.len()).any(|w| w == text.as_bytes()))
    }
}

pub trait Tool {
    fn tool(&mut self, name: &str, args: Value) -> Result<String, String>;
}
impl Tool for Memory {
    fn tool(&mut self, name: &str, args: Value) -> Result<String, String> {
        let r = handle(self, &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": name, "arguments": args } }), "AI").unwrap().unwrap();
        let text = r["result"]["content"][0]["text"].as_str().unwrap().to_string();
        if r["result"]["isError"] == true {
            Err(text)
        } else {
            Ok(text)
        }
    }
}

/// A model of a few words in the format of the real one: words of one meaning share a direction. (name, content)
pub fn tiny_files() -> Vec<(String, Vec<u8>)> {
    let meanings: [&[&str]; 3] = [&["бэкапы", "бэкап", "backup", "backups"], &["отпуск", "vacation"], &["дверь", "door"]];
    let mut vocab = vec![json!(["[PAD]", -20.0]), json!(["[UNK]", -20.0]), json!(["▁", -5.0])];
    let mut rows = vec![[0f32; 8]; 3];
    for (i, ws) in meanings.iter().enumerate() {
        for w in *ws {
            vocab.push(json!([format!("▁{w}"), -8.0]));
            let mut r = [0f32; 8];
            r[i] = 1.0;
            rows.push(r);
        }
    }
    let data: Vec<u8> = rows.iter().flatten().flat_map(|x| x.to_le_bytes()).collect();
    let head = json!({ "embeddings": { "dtype": "F32", "shape": [rows.len(), 8], "data_offsets": [0, data.len()] } }).to_string();
    let model = [&(head.len() as u64).to_le_bytes()[..], head.as_bytes(), &data].concat();
    let tokenizer = json!({
        "normalizer": { "type": "Replace", "pattern": { "Regex": "\\s+" }, "content": " " },
        "pre_tokenizer": { "type": "Metaspace", "replacement": "▁", "prepend_scheme": "always", "split": false },
        "model": { "type": "Unigram", "unk_id": 1, "byte_fallback": false, "vocab": vocab }
    });
    vec![("tokenizer.json".into(), tokenizer.to_string().into_bytes()), ("model.safetensors".into(), model)]
}

pub fn tiny_model(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    for (name, b) in tiny_files() {
        std::fs::write(dir.join(name), b).unwrap();
    }
}
