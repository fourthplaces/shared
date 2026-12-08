//! Tiny storage harness shared by the four programs: the "database you bring".
use attest::{Attestation, Question, QuestionId, RecordFailed, Reader, Rejection, Stored};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Default, Serialize, Deserialize)]
pub struct Db {
    /// key = "question/attestor" -> row json
    pub by_attestor: BTreeMap<String, String>,
    /// key = "question/role-json" -> row json (latest wins); used to show the old answer while refreshing
    pub by_role: BTreeMap<String, String>,
    /// registry: attestor id -> identity json (so "which prompt was that" can be answered)
    pub registry: BTreeMap<String, String>,
    /// how many times each label's obtain() ran (the paid calls)
    #[serde(skip)]
    pub calls: BTreeMap<String, u64>,
}

impl Db {
    pub fn put<Q: Question, A: Serialize>(&mut self, a: &Attestation<Q, A>, reader: &Reader<Q, A>) {
        let row = serde_json::to_string(a).unwrap();
        let role = serde_json::to_string(&reader.identity().role()).unwrap();
        self.by_attestor.insert(format!("{}/{}", a.question(), a.attestor()), row.clone());
        self.by_role.insert(format!("{}/{}", a.question(), role), row);
        self.registry.insert(a.attestor().to_string(), serde_json::to_string(reader.identity()).unwrap());
    }

    /// Ok(Some(att)) current; Ok(None) miss or stale (and says why on stdout); Err unreadable row.
    pub fn current<Q: Question, A: Serialize + DeserializeOwned>(
        &self,
        reader: &Reader<Q, A>,
        q: &Q,
        label: &str,
    ) -> Result<Option<Attestation<Q, A>>, serde_json::Error> {
        let id = match QuestionId::from_question(q) {
            Ok(id) => id,
            Err(e) => {
                say(&format!("  [{label}] REFUSED, the question has no id: {e}"));
                return Ok(None);
            }
        };
        let key = format!("{}/{}", id, reader.id());
        if let Some(json) = self.by_attestor.get(&key) {
            let stored: Stored<A> = serde_json::from_str(json)?;
            return Ok(match stored.into_current(reader, q) {
                Ok(a) => Some(a),
                Err(why) => {
                    say(&format!("  [{label}] stored row not current: {why}"));
                    None
                }
            });
        }
        // exact key missed: look through the role index to say what we would have shown
        let role = serde_json::to_string(&reader.identity().role()).unwrap();
        if let Some(json) = self.by_role.get(&format!("{}/{}", id, role)) {
            let stored: Stored<A> = serde_json::from_str(json)?;
            match stored.into_current(reader, q) {
                Ok(a) => return Ok(Some(a)),
                Err(Rejection::AttestorChanged(_)) => say(&format!("  [{label}] attestor moved (role row exists, old answer shown while refreshing)")),
                Err(why) => say(&format!("  [{label}] role row not current: {why}")),
            }
        } else {
            say(&format!("  [{label}] miss"));
        }
        Ok(None)
    }

    pub fn save(&self, path: &str) {
        std::fs::write(path, serde_json::to_string_pretty(self).unwrap()).unwrap();
    }
    pub fn load(path: &str) -> Db {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// Current row if there is one, else obtain, store, return. Counts obtain() calls per label.
    pub fn ensure<Q: Question, A: Serialize + DeserializeOwned>(
        &mut self,
        who: &Reader<Q, A>,
        q: &Q,
        label: &str,
        obtain: impl FnOnce() -> Result<Attestation<Q, A>, RecordFailed>,
    ) -> Attestation<Q, A> {
        if let Some(a) = self.current(who, q, label).expect("unreadable row") {
            return a;
        }
        *self.calls.entry(label.to_string()).or_default() += 1;
        let a = obtain().expect("obtain failed");
        self.put(&a, who);
        a
    }
}

/// Reasons print unless QUIET is set.
pub fn say(s: &str) {
    if std::env::var("QUIET").is_err() {
        println!("{s}");
    }
}
