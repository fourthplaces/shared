//! The store a caller writes around the library (it has no API for one): rows keyed by (question, attestor),
//! a second index by (question, role) that finds the previous row of a bumped attestor, and a refresh.
//! The two maps are two columns of your table; a row is JSON text. `cargo run --example store`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing, reason = "an example asserts by panicking: a demo that fails is the report")]

use attest::{crate_name, Answer, Attestation, Function, Question, QuestionId, RecordFailed, Reader, Rejection, Stored};
use serde::{de::DeserializeOwned, Serialize};
use std::collections::HashMap;

#[derive(Default)]
struct Store(HashMap<(String, String), String>, HashMap<(String, String), String>); // by attestor, by role

type Found<Q, A> = Option<Result<Attestation<Q, A>, Rejection<A>>>; // None: no row; Err: its `stored()` is the row to show while re-asking

impl Store {
    fn put<Q: Question, A: Serialize>(&mut self, who: &Reader<Q, A>, a: &Attestation<Q, A>) -> serde_json::Result<()> {
        let (row, question) = (serde_json::to_string(a)?, a.question().to_string());
        self.1.insert((question.clone(), serde_json::to_string(&who.identity().role())?), row.clone());
        self.0.insert((question, a.attestor().to_string()), row);
        Ok(())
    }

    // `QuestionId::from_question` is where a question that holds an answer about the wrong thing is refused: before any lookup, before any spend.
    fn get<Q: Question, A: Serialize + DeserializeOwned>(&self, who: &Reader<Q, A>, q: &Q) -> Result<Found<Q, A>, Box<dyn std::error::Error>> {
        let question = QuestionId::from_question(q)?.to_string();
        let role = (question.clone(), serde_json::to_string(&who.identity().role())?);
        let Some(row) = self.0.get(&(question, who.id().to_string())).or_else(|| self.1.get(&role)) else { return Ok(None) };
        Ok(Some(serde_json::from_str::<Stored<A>>(row)?.into_current(who, q)))
    }

    fn refresh<Q: Question, A: Serialize + DeserializeOwned>(
        &mut self,
        who: &Reader<Q, A>,
        q: &Q,
        obtain: impl FnOnce(&Q) -> Result<Attestation<Q, A>, RecordFailed>,
    ) -> Result<Attestation<Q, A>, Box<dyn std::error::Error>> {
        if let Some(Ok(current)) = self.get(who, q)? {
            return Ok(current);
        }
        let fresh = obtain(q)?;
        self.put(who, &fresh)?;
        Ok(fresh)
    }
}

#[derive(Question)]
#[question(kind = "example.word.v1", output = u64)]
struct Word(String);

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let v1 = Function::new(crate_name!(), "len", "1", |w: &Word| Answer::Given(w.0.len() as u64))?;
    let v2 = Function::new(crate_name!(), "len", "2", |w: &Word| Answer::Given(w.0.len() as u64))?;
    let (mut store, q) = (Store::default(), Word("lake".into()));
    store.refresh(&v1, &q, |q| v1.ask(q))?;
    // The code is bumped: the exact key misses, the role key still has the old row to show meanwhile.
    let Some(Err(why)) = store.get(&v2, &q)? else { unreachable!() };
    println!("showing {:?} while re-asking: {why}", why.stored().unverified());
    store.refresh(&v2, &q, |q| v2.ask(q))?;
    assert!(matches!(store.get(&v2, &q)?, Some(Ok(_))) && store.get(&v1, &Word("other".into()))?.is_none());
    Ok(())
}
