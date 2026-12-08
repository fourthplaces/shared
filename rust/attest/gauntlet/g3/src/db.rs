// Shared by the four programs: the "bring your own database" part. Not counted in program LOC.
use attest::{Attestation, Question, QuestionId, Reader, Rejection, Stored};
use serde::{de::DeserializeOwned, Serialize};
use std::collections::BTreeMap;

pub enum Lookup<Q: Question, A> {
    Current(Attestation<Q, A>),
    Miss,
    Stale(Rejection<A>),
    Unreadable(String),
}

#[derive(Default)]
pub struct Db(pub BTreeMap<String, String>, pub BTreeMap<(String, String), String>);

impl Db {
    pub fn put<Q: Question, A: Serialize>(&mut self, a: &Attestation<Q, A>) {
        self.0.insert(format!("{}/{}", a.question(), a.attestor()), serde_json::to_string(a).unwrap());
    }
    // second index (question, role): the latest row of that role, for "show the old answer while refreshing"
    pub fn put_r<Q: Question, A: Serialize>(&mut self, r: &Reader<Q, A>, a: &Attestation<Q, A>) {
        self.put(a);
        self.1.insert((a.question().to_string(), serde_json::to_string(&r.identity().role()).unwrap()), serde_json::to_string(a).unwrap());
    }
    pub fn get_by_role<Q: Question, A: Serialize + DeserializeOwned>(&self, r: &Reader<Q, A>, q: &Q) -> Lookup<Q, A> {
        let Ok(id) = QuestionId::from_question(q) else { return Lookup::Miss };
        let key = (id.to_string(), serde_json::to_string(&r.identity().role()).unwrap());
        match self.1.get(&key) {
            None => Lookup::Miss,
            Some(json) => match serde_json::from_str::<Stored<A>>(json) {
                Err(e) => Lookup::Unreadable(e.to_string()),
                Ok(s) => match s.into_current(r, q) { Ok(a) => Lookup::Current(a), Err(why) => Lookup::Stale(why) },
            },
        }
    }
    pub fn get<Q: Question, A: Serialize + DeserializeOwned>(&self, r: &Reader<Q, A>, q: &Q) -> Lookup<Q, A> {
        // a question with no id (it holds an answer about the wrong thing) has no row: a miss, and `ask` refuses it for good
        let Ok(id) = QuestionId::from_question(q) else { return Lookup::Miss };
        let key = format!("{}/{}", id, r.id());
        match self.0.get(&key) {
            None => Lookup::Miss,
            Some(json) => match serde_json::from_str::<Stored<A>>(json) {
                Err(e) => Lookup::Unreadable(e.to_string()),
                Ok(s) => match s.into_current(r, q) {
                    Ok(a) => Lookup::Current(a),
                    Err(why) => Lookup::Stale(why),
                },
            },
        }
    }
}
