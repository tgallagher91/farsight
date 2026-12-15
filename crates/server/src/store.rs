//! Enrolled machines in `machines.json` and the audit log in `audit.jsonl`.

use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Machine {
    pub id: String,
    pub name: String,
    pub os: String,
    pub version: String,
    /// Hex of the 32-byte Ed25519 key.
    pub public_key: String,
    pub last_seen: u64,
}

impl Machine {
    pub fn key(&self) -> Option<[u8; 32]> {
        let b = self.public_key.as_bytes();
        let mut out = [0u8; 32];
        if b.len() != 64 {
            return None;
        }
        for (o, pair) in out.iter_mut().zip(b.chunks(2)) {
            *o = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
        }
        Some(out)
    }
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

// ponytail: the whole machine list is rewritten on each change, and the audit tail is read
// by scanning the whole file. Both are fine for hundreds of machines; use a database beyond that.
pub struct Store {
    dir: PathBuf,
    machines: Mutex<Vec<Machine>>,
    audit: Mutex<File>,
}

impl Store {
    pub fn open(dir: &Path) -> io::Result<Store> {
        fs::create_dir_all(dir)?;
        let machines = match fs::read(dir.join("machines.json")) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| {
                io::Error::new(io::ErrorKind::InvalidData, format!("machines.json: {e}"))
            })?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        let audit = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("audit.jsonl"))?;
        Ok(Store {
            dir: dir.into(),
            machines: Mutex::new(machines),
            audit: Mutex::new(audit),
        })
    }

    pub fn list(&self) -> Vec<Machine> {
        self.machines.lock().unwrap().clone()
    }

    pub fn get(&self, id: &str) -> Option<Machine> {
        self.machines
            .lock()
            .unwrap()
            .iter()
            .find(|m| m.id == id)
            .cloned()
    }

    /// Applies `f` to a copy of the list and keeps the result only once it is on disk.
    fn change<T>(&self, f: impl FnOnce(&mut Vec<Machine>) -> T) -> io::Result<T> {
        let mut guard = self.machines.lock().unwrap();
        let mut next = guard.clone();
        let out = f(&mut next);
        self.write(&next)?;
        *guard = next;
        Ok(out)
    }

    fn write(&self, machines: &[Machine]) -> io::Result<()> {
        let tmp = self.dir.join("machines.json.tmp");
        let mut f = File::create(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(machines).expect("machines serialise"))?;
        f.sync_all()?;
        fs::rename(&tmp, self.dir.join("machines.json"))?;
        // Windows cannot open a directory like this; the rename is as durable as it gets there.
        #[cfg(unix)]
        File::open(&self.dir)?.sync_all()?;
        Ok(())
    }

    pub fn add(&self, m: Machine) -> io::Result<()> {
        self.change(|v| v.push(m))
    }

    pub fn remove(&self, id: &str) -> io::Result<bool> {
        self.change(|v| {
            let n = v.len();
            v.retain(|m| m.id != id);
            v.len() != n
        })
    }

    /// Records a connect or disconnect. Failing to save this is not worth refusing the agent.
    pub fn seen(&self, id: &str, details: Option<(&str, &str, &str)>) {
        if self.get(id).is_none() {
            return;
        }
        let r = self.change(|v| {
            if let Some(m) = v.iter_mut().find(|m| m.id == id) {
                m.last_seen = now_secs();
                if let Some((name, os, version)) = details {
                    (m.name, m.os, m.version) = (name.into(), os.into(), version.into());
                }
            }
        });
        if let Err(e) = r {
            eprintln!("could not save machines.json: {e}");
        }
    }

    /// Appends one line. `fields` is a JSON object; never put secrets in it.
    pub fn audit(&self, event: &str, mut fields: serde_json::Value) {
        fields["time"] = now_secs().into();
        fields["event"] = event.into();
        let mut line = fields.to_string();
        line.push('\n');
        let mut f = self.audit.lock().unwrap();
        if let Err(e) = f.write_all(line.as_bytes()).and_then(|()| f.sync_data()) {
            eprintln!("could not write audit.jsonl: {e}");
        }
    }

    /// The newest `limit` entries, newest first.
    pub fn audit_tail(&self, limit: usize) -> Vec<serde_json::Value> {
        let text = fs::read_to_string(self.dir.join("audit.jsonl")).unwrap_or_default();
        text.lines()
            .rev()
            .filter_map(|l| serde_json::from_str(l).ok())
            .take(limit)
            .collect()
    }
}
