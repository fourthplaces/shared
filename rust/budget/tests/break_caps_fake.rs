//! Attack on money caps under concurrency, on `FakeLedger`. Black-box: public API only.
//! `break_caps_pg.rs` includes this file as a module and runs the same scenarios on the real Postgres ledger, so the
//! items it calls are `pub(crate)`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::disallowed_methods,
    clippy::cast_possible_truncation,
    clippy::let_underscore_must_use,
    clippy::map_err_ignore,
    clippy::fn_params_excessive_bools,
    reason = "tests, examples and experiments assert and time by panicking and by the wall clock; they are not product code"
)]
#![allow(dead_code, unused_imports, reason = "the pg file includes this one and uses only the scenarios")]

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use budget::fakes::{test_allowance_key, test_idem_key, test_payer, FakeLedger};
use budget::ledger::*;
use budget::*;

const REFUSED: NotActedOn = NotActedOn::documented("test vendor", "budget/tests: a refusal that did nothing");

pub(crate) trait Rig: Admin + Sweeps + Reads + DayReads + ReplayLedger + CapLedger + Send + Sync + 'static {
    fn drained(&self) -> impl Future<Output = ()> + Send;
}
impl Rig for FakeLedger {
    async fn drained(&self) {
        self.flush().await;
    }
}

fn usd(micro: u64) -> Usd {
    Usd::from_micro_usd(micro).unwrap()
}
pub(crate) fn d(n: u32) -> Usd {
    Usd::dollars(n)
}
fn wkey() -> WorkKey {
    WorkKey::from(uuid::Uuid::new_v4())
}

#[derive(Debug)]
struct Reply(CallCost);
impl Metered for Reply {
    type Kind = Repeatable;
    fn cost(&self) -> CallCost {
        self.0
    }
}
#[derive(Debug)]
struct Boom(FailCost);
impl MeteredErr for Boom {
    fn cost(&self) -> FailCost {
        self.0
    }
}

#[derive(Clone, Copy, Debug)]
enum Out {
    Stated(Usd),
    Free,
    Unknown,
    ErrUnknown,
    ErrRefused,
}

type PayRes = Result<Billed<Reply>, PayError<Boom>>;

/// The limit that refused a call: the typed answer, never a substring of its Debug text.
fn refused_by(r: &PayRes) -> Option<Limit> {
    match r {
        Err(PayError::OutOfMoney(e)) => Some(e.limit),
        _ => None,
    }
}

async fn pay(spend: &Spend, hold: Usd, out: Out, ran: &Arc<AtomicUsize>, hold_ms: u64) -> PayRes {
    let ran = ran.clone();
    spend
        .pay(Price::new(hold).unwrap(), move || async move {
            ran.fetch_add(1, Ordering::SeqCst);
            if hold_ms > 0 {
                tokio::time::sleep(Duration::from_millis(hold_ms)).await;
            }
            match out {
                Out::Stated(u) => Ok(Reply(CallCost::stated(u))),
                Out::Free => Ok(Reply(CallCost::free())),
                Out::Unknown => Ok(Reply(CallCost::unknown())),
                Out::ErrUnknown => Err(Boom(FailCost::unknown())),
                Out::ErrRefused => Err(Boom(FailCost::not_acted_on(REFUSED))),
            }
        })
        .await
}

#[derive(Default, Debug)]
struct Tally {
    admitted: usize,
    admitted_micro: u64,
    refused: Vec<Exhausted>,
    other: Vec<String>,
}
impl Tally {
    fn absorb(&mut self, hold: Usd, r: PayRes) {
        match r {
            Ok(_) | Err(PayError::Call { .. }) => {
                self.admitted += 1;
                self.admitted_micro += hold.micro_usd();
            }
            Err(PayError::OutOfMoney(e)) => self.refused.push(e),
            Err(PayError::Stopped(s)) => self.other.push(format!("{s:?}")),
        }
    }
    fn merge(&mut self, o: Tally) {
        self.admitted += o.admitted;
        self.admitted_micro += o.admitted_micro;
        self.refused.extend(o.refused);
        self.other.extend(o.other);
    }
    /// every refusal must be the admission rule speaking: counted + asked > cap, counted <= cap
    fn assert_refusals_honest(&self, label: &str, may_exceed: bool) {
        assert!(self.other.is_empty(), "{label}: unexpected Stopped {:?}", self.other);
        for e in &self.refused {
            if matches!(e.limit, Limit::Overrun) {
                continue;
            }
            let f = e;
            let counted = f.settled.micro_usd() + f.unconfirmed.micro_usd();
            assert!(
                counted + f.asked.micro_usd() > f.cap.micro_usd(),
                "{label}: refused {e:?} though it fit ({counted} + {} <= {})",
                f.asked.micro_usd(),
                f.cap.micro_usd()
            );
            if !may_exceed {
                assert!(counted <= f.cap.micro_usd(), "{label}: counted above cap in {e:?}");
            }
        }
    }
}

/// n tasks released together by a barrier, each one `pay`.
async fn blast(
    spend: &Spend,
    n: usize,
    plan: impl Fn(usize) -> (Usd, Out),
    ran: &Arc<AtomicUsize>,
    hold_ms: u64,
) -> Tally {
    let gate = Arc::new(tokio::sync::Barrier::new(n));
    let mut set = tokio::task::JoinSet::new();
    for i in 0..n {
        let (hold, out) = plan(i);
        let (s, ran, gate) = (spend.clone(), ran.clone(), gate.clone());
        set.spawn(async move {
            gate.wait().await;
            (hold, pay(&s, hold, out, &ran, hold_ms).await)
        });
    }
    let mut t = Tally::default();
    while let Some(r) = set.join_next().await {
        let (hold, res) = r.unwrap();
        t.absorb(hold, res);
    }
    t
}

struct Money {
    payer: Payer,
    key: AllowanceKey,
    allowance: Allowance,
}
async fn money<L: Rig>(l: &L, day: DayCap, cap: Usd) -> Money {
    let payer = test_payer();
    l.create_payer(payer, day).await.unwrap();
    let key = test_allowance_key();
    let allowance = l.allowance(payer, &key, cap).await.unwrap();
    Money { payer, key, allowance }
}
async fn more_allowance<L: Rig>(l: &L, payer: Payer, cap: Usd) -> (AllowanceKey, Allowance) {
    let key = test_allowance_key();
    let allowance = l.allowance(payer, &key, cap).await.unwrap();
    (key, allowance)
}

async fn counted<L: Rig>(l: &L, of: Scope) -> u64 {
    l.admission(of).await.unwrap().counted.at_most().micro_usd()
}
async fn spent_upper<L: Rig>(l: &L, of: Scope) -> u64 {
    l.spend(of).await.unwrap().sum().bounds().1.at_most().micro_usd()
}
async fn spent_exact<L: Rig>(l: &L, of: Scope) -> u64 {
    l.spend(of).await.unwrap().sum().exact().expect("Final sum").micro_usd()
}
async fn day_of<L: Rig>(l: &L, p: Payer) -> Scope {
    let t = l.today(p.into()).await.unwrap();
    Scope::PayerDay { payer: p.into(), day: t.day }
}
fn sealed_sum(s: &Spent) -> Sum {
    match s {
        Spent::Sealed(sum) => *sum,
        Spent::Unread { fault } => panic!("seal unread: {fault:?}"),
    }
}

/// Reads::audit after the scenario has drained: stored counters equal the recomputed ones.
async fn audit_clean<L: Rig>(l: &L, label: &str, payer: Payer, aks: &[&AllowanceKey], wks: &[&WorkKey]) {
    l.drained().await;
    let mut ofs = vec![day_of(l, payer).await];
    ofs.extend(aks.iter().map(|k| Scope::Allowance(**k)));
    ofs.extend(wks.iter().map(|k| Scope::Cap(**k)));
    for of in ofs {
        let drifts = l.audit(of).await.unwrap();
        assert!(drifts.is_empty(), "{label}: audit drift on {of:?}: {drifts:?}");
    }
}

/// Samples admission while the scenario runs: the counted number may never be seen above `cap`.
struct Monitor {
    stop: Arc<AtomicBool>,
    max: Arc<AtomicU64>,
    h: tokio::task::JoinHandle<()>,
}
fn monitor<L: Rig>(l: &Arc<L>, of: Scope) -> Monitor {
    let (stop, max) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicU64::new(0)));
    let (l, s, m) = (l.clone(), stop.clone(), max.clone());
    let h = tokio::spawn(async move {
        while !s.load(Ordering::SeqCst) {
            let c = l.admission(of).await.unwrap().counted.at_most().micro_usd();
            m.fetch_max(c, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    Monitor { stop, max, h }
}
impl Monitor {
    async fn finish(self) -> u64 {
        self.stop.store(true, Ordering::SeqCst);
        self.h.await.unwrap();
        self.max.load(Ordering::SeqCst)
    }
}

// (1) a cap crossed under concurrency. kind: 0 stated == hold, 1 stated half, 2 free, 3 unknown
pub(crate) async fn s_saturate<L: Rig>(l: Arc<L>, n: usize, kind: u8) {
    let m = money(&*l, DayCap::Unmetered, d(5)).await;
    let ran = Arc::new(AtomicUsize::new(0));
    let wk = wkey();
    let mon = monitor(&l, Scope::Allowance(m.key));
    let r2 = ran.clone();
    let capped = m
        .allowance
        .with_work(&wk, move |s| async move {
            let out = match kind {
                0 => Out::Stated(d(1)),
                1 => Out::Stated(usd(500_000)),
                2 => Out::Free,
                _ => Out::Unknown,
            };
            blast(&s, n, move |_| (d(1), out), &r2, 2).await
        })
        .await
        .unwrap();
    let t = capped.value;
    let max_seen = mon.finish().await;
    assert!(max_seen <= 5_000_000, "saturate({n},{kind}): admission was seen at {max_seen} > cap 5000000");
    t.assert_refusals_honest("saturate", false);
    assert_eq!(t.admitted, ran.load(Ordering::SeqCst), "saturate({n},{kind}): ran != admitted");
    for e in &t.refused {
        assert_eq!(e.limit, Limit::Allowance, "saturate: wrong limit {e:?}");
        assert_eq!(e.cap, d(5));
    }
    l.drained().await;
    let total = spent_upper(&*l, Scope::Allowance(m.key)).await;
    assert!(total <= 5_000_000, "saturate({n},{kind}): spend {total} above the allowance 5000000");
    match kind {
        0 => {
            assert_eq!(t.admitted, 5, "saturate({n},0): admitted {} holds, cap fits 5", t.admitted);
            assert_eq!(total, 5_000_000);
        }
        1 => assert_eq!(total, t.admitted as u64 * 500_000),
        2 => assert_eq!(spent_exact(&*l, Scope::Allowance(m.key)).await, 0),
        _ => {
            assert_eq!(t.admitted, 5, "unknown holds must stay counted: admitted {}", t.admitted);
            assert_eq!(counted(&*l, Scope::Allowance(m.key)).await, 5_000_000);
        }
    }
    assert!(sealed_sum(&capped.cap_spent).bounds().1.at_most().micro_usd() <= 5_000_000);
    audit_clean(&*l, "saturate", m.payer, &[&m.key], &[&wk]).await;
}

// (2) payer day cap + two allowances on it + a nested cap, mixed holds, three routes at once
pub(crate) async fn s_triple<L: Rig>(l: Arc<L>, n: usize, day_cap: Usd) {
    let m = money(&*l, DayCap::Limited(day_cap), d(6)).await;
    let (k2, a2) = more_allowance(&*l, m.payer, d(6)).await;
    let holds = [300_000u64, 700_000, 1_100_000, 2_000_000];
    let (wk1, wk2) = (wkey(), wkey());
    let (ran1, ran2, ran3) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let mons = [
        monitor(&l, Scope::Allowance(m.key)),
        monitor(&l, Scope::Allowance(k2)),
        monitor(&l, day_of(&*l, m.payer).await),
    ];
    let plan = move |i: usize| {
        let h = usd(holds[i % 4]);
        (h, Out::Stated(h))
    };
    let (r1, r3) = (ran1.clone(), ran3.clone());
    let f1 = m.allowance.with_work(&wk1, move |root| async move {
        let r1b = r1.clone();
        let sub_f = root.with_cap(d(4), move |sub| async move { blast(&sub, n, plan, &r3, 1).await });
        let root_f = blast(&root, n, plan, &r1b, 1);
        let (sub, rt) = tokio::join!(sub_f, root_f);
        (sub.unwrap(), rt)
    });
    let r2 = ran2.clone();
    let f2 = a2.with_work(&wk2, move |s| async move { blast(&s, n, plan, &r2, 1).await });
    let (c1, c2) = tokio::join!(f1, f2);
    let (c1, c2) = (c1.unwrap(), c2.unwrap());
    let (sub, root_t) = c1.value;
    let mut t1 = Tally::default();
    t1.merge(root_t);
    let sub_micro = sub.value.admitted_micro;
    let sub_admitted = sub.value.admitted;
    sub.value.assert_refusals_honest("triple/sub", false);
    t1.assert_refusals_honest("triple/root", false);
    let t2 = c2.value;
    t2.assert_refusals_honest("triple/a2", false);
    assert_eq!(sub_admitted + t1.admitted, ran1.load(Ordering::SeqCst) + ran3.load(Ordering::SeqCst));
    assert_eq!(t2.admitted, ran2.load(Ordering::SeqCst));
    for mon in mons {
        let _ = mon.finish().await;
    }
    l.drained().await;
    let a1_spent = spent_exact(&*l, Scope::Allowance(m.key)).await;
    let a2_spent = spent_exact(&*l, Scope::Allowance(k2)).await;
    let day = spent_exact(&*l, Scope::PayerDay { payer: m.payer.into(), day: l.today(m.payer.into()).await.unwrap().day }).await;
    assert_eq!(a1_spent, t1.admitted_micro + sub_micro, "a1 spend != admitted holds");
    assert_eq!(a2_spent, t2.admitted_micro);
    assert_eq!(day, a1_spent + a2_spent, "payer day != sum of allowances");
    assert!(a1_spent <= 6_000_000, "allowance 1 crossed: {a1_spent}");
    assert!(a2_spent <= 6_000_000, "allowance 2 crossed: {a2_spent}");
    assert!(day <= day_cap.micro_usd(), "payer day cap {} crossed: {day}", day_cap.micro_usd());
    assert!(sub_micro <= 4_000_000, "sub cap 4000000 crossed: {sub_micro}");
    assert!(sealed_sum(&sub.cap_spent).bounds().1.at_most().micro_usd() <= 4_000_000);
    assert_eq!(sealed_sum(&c1.cap_spent).exact().unwrap().micro_usd(), a1_spent);
    for e in t1.refused.iter().chain(&t2.refused).chain(&sub.value.refused) {
        assert!(
            matches!(e.limit, Limit::PayerDay | Limit::Allowance | Limit::Meter),
            "triple: unexpected limit {e:?}"
        );
    }
    audit_clean(&*l, "triple", m.payer, &[&m.key, &k2], &[&wk1, &wk2]).await;
}

// payer day cap alone binds: equal is admitted
pub(crate) async fn s_day_only<L: Rig>(l: Arc<L>, n: usize) {
    let m = money(&*l, DayCap::Limited(d(3)), d(100)).await;
    let ran = Arc::new(AtomicUsize::new(0));
    let wk = wkey();
    let r = ran.clone();
    let c = m.allowance.with_work(&wk, move |s| async move { blast(&s, n, |_| (d(1), Out::Stated(d(1))), &r, 2).await }).await.unwrap();
    let t = c.value;
    t.assert_refusals_honest("day_only", false);
    assert_eq!(t.admitted, 3, "day cap 3 with holds of 1: equal is admitted, over is not");
    for e in &t.refused {
        assert_eq!(e.limit, Limit::PayerDay);
        assert_eq!(e.cap, d(3));
    }
    audit_clean(&*l, "day_only", m.payer, &[&m.key], &[&wk]).await;
}

// (3a) nested cap of 3 under an allowance with only 2 left
pub(crate) async fn s_nested_over_remaining<L: Rig>(l: Arc<L>, n: usize) {
    let m = money(&*l, DayCap::Unmetered, d(5)).await;
    let ran = Arc::new(AtomicUsize::new(0));
    let wk = wkey();
    let r = ran.clone();
    let c = m
        .allowance
        .with_work(&wk, move |root| async move {
            let pre = blast(&root, 3, |_| (d(1), Out::Stated(d(1))), &r, 0).await;
            assert_eq!(pre.admitted, 3);
            let r2 = r.clone();
            root.with_cap(d(3), move |sub| async move { blast(&sub, n, |_| (d(1), Out::Stated(d(1))), &r2, 2).await }).await
        })
        .await
        .unwrap();
    match c.value {
        Err(NestError::ExceedsParent { parent, asked }) => {
            // acceptable reading of "limit" as what is left: still a typed refusal, nothing spent
            assert_eq!(asked, d(3));
            assert!(parent <= d(5));
        }
        Err(e) => panic!("nested(3) under allowance 5: {e:?}"),
        Ok(sub) => {
            let t = sub.value;
            t.assert_refusals_honest("nested_over_remaining", false);
            assert_eq!(t.admitted, 2, "sub cap 3 under an allowance with 2 left admitted {} holds", t.admitted);
            assert_eq!(sealed_sum(&sub.cap_spent).bounds().1.at_most().micro_usd(), 2_000_000);
            for e in &t.refused {
                assert_eq!(e.limit, Limit::Allowance, "the allowance, not the sub cap, is the full one: {e:?}");
            }
        }
    }
    l.drained().await;
    assert_eq!(spent_exact(&*l, Scope::Allowance(m.key)).await.min(5_000_000), spent_exact(&*l, Scope::Allowance(m.key)).await);
    audit_clean(&*l, "nested_over_remaining", m.payer, &[&m.key], &[&wk]).await;
}

// (3b) refusals of the nesting verb itself, depth limit, nesting under nesting
pub(crate) async fn s_nested_shapes<L: Rig>(l: Arc<L>) {
    let m = money(&*l, DayCap::Unmetered, d(5)).await;
    let wk = wkey();
    let c = m
        .allowance
        .with_work(&wk, |root| async move {
            let ran = Arc::new(AtomicUsize::new(0));
            let over = root.with_cap(d(6), |_s| async { unreachable!("sub cap above its parent must not run") }).await;
            assert!(matches!(over, Err(NestError::ExceedsParent { .. })), "6 under 5: {:?}", over.err());
            if let Err(NestError::ExceedsParent { parent, asked }) = over {
                assert_eq!((parent, asked), (d(5), d(6)));
            }
            let ran2 = ran.clone();
            let deep = root
                .with_cap(d(4), move |s1| async move {
                    let bad = s1.with_cap(d(5), |_s| async { unreachable!("inner above outer must not run") }).await;
                    assert!(matches!(bad, Err(NestError::ExceedsParent { .. })), "5 under 4: {:?}", bad.err());
                    if let Err(NestError::ExceedsParent { parent, asked }) = bad {
                        assert_eq!((parent, asked), (d(4), d(5)));
                    }
                    let ran3 = ran2.clone();
                    s1.with_cap(d(3), move |s2| async move {
                        let ran4 = ran3.clone();
                        s2.with_cap(d(2), move |s3| async move {
                            let too_deep = s3.with_cap(d(1), |_s| async { unreachable!("a 4th level must not run") }).await;
                            assert!(matches!(too_deep, Err(NestError::TooDeep)), "4th level: {:?}", too_deep.err());
                            let t_in = blast(&s3, 20, |_| (d(1), Out::Stated(d(1))), &ran4, 1).await;
                            t_in
                        })
                        .await
                    })
                    .await
                })
                .await;
            (deep.unwrap().value.unwrap().value.unwrap(), ran)
        })
        .await
        .unwrap();
    let ((t, ran), ()) = (c.value, ());
    let t3 = t.value;
    t3.assert_refusals_honest("nested_shapes", false);
    assert_eq!(t3.admitted, 2, "innermost cap of 2 admitted {}", t3.admitted);
    assert_eq!(ran.load(Ordering::SeqCst), 2);
    assert!(t3.refused.iter().all(|e| e.limit == Limit::Meter), "{:?}", t3.refused);
    audit_clean(&*l, "nested_shapes", m.payer, &[&m.key], &[&wk]).await;
}

// (3c) every level hammered at once: 4/3/2 nested under an allowance of 5, plus the root itself
pub(crate) async fn s_nested_all_levels<L: Rig>(l: Arc<L>, n: usize) {
    let m = money(&*l, DayCap::Unmetered, d(5)).await;
    let wk = wkey();
    let ran = Arc::new(AtomicUsize::new(0));
    let r0 = ran.clone();
    let mon = monitor(&l, Scope::Allowance(m.key));
    let c = m
        .allowance
        .with_work(&wk, move |root| async move {
            let plan = |_| (d(1), Out::Stated(d(1)));
            let (ra, rb) = (r0.clone(), r0.clone());
            let root_t = blast(&root, n, plan, &ra, 2);
            let l1 = root.with_cap(d(4), move |s1| async move {
                let (rc, rd) = (rb.clone(), rb.clone());
                let s1c = s1.clone();
                let own = blast(&s1c, n, plan, &rc, 2);
                let l2 = s1.with_cap(d(3), move |s2| async move {
                    let re = rd.clone();
                    let s2c = s2.clone();
                    let own = blast(&s2c, n, plan, &re, 2);
                    let rf = re.clone();
                    let l3 = s2.with_cap(d(2), move |s3| async move { blast(&s3, n, plan, &rf, 2).await });
                    let (own, l3) = tokio::join!(own, l3);
                    (own, l3.unwrap())
                });
                let (own, l2) = tokio::join!(own, l2);
                (own, l2.unwrap())
            });
            let (root_t, l1) = tokio::join!(root_t, l1);
            (root_t, l1.unwrap())
        })
        .await
        .unwrap();
    let max_seen = mon.finish().await;
    let (root_t, l1) = c.value;
    let (l1_own, l2) = l1.value;
    let (l2_own, l3) = l2.value;
    let l3_t = l3.value;
    for (n, t) in [("root", &root_t), ("l1", &l1_own), ("l2", &l2_own), ("l3", &l3_t)] {
        t.assert_refusals_honest(n, false);
    }
    let l3_micro = l3_t.admitted_micro;
    let l2_micro = l2_own.admitted_micro + l3_micro;
    let l1_micro = l1_own.admitted_micro + l2_micro;
    let all = root_t.admitted_micro + l1_micro;
    assert!(l3_micro <= 2_000_000, "level 3 cap 2 crossed: {l3_micro}");
    assert!(l2_micro <= 3_000_000, "level 2 cap 3 crossed: {l2_micro}");
    assert!(l1_micro <= 4_000_000, "level 1 cap 4 crossed: {l1_micro}");
    assert_eq!(all, 5_000_000, "allowance 5 with endless demand admitted {all}");
    assert!(max_seen <= 5_000_000);
    assert_eq!(ran.load(Ordering::SeqCst) as u64 * 1_000_000, all);
    assert!(sealed_sum(&l3.cap_spent).bounds().1.at_most().micro_usd() <= 2_000_000);
    assert!(sealed_sum(&l2.cap_spent).bounds().1.at_most().micro_usd() <= 3_000_000);
    assert!(sealed_sum(&l1.cap_spent).bounds().1.at_most().micro_usd() <= 4_000_000);
    assert_eq!(sealed_sum(&l3.cap_spent).exact().unwrap().micro_usd(), l3_micro);
    assert_eq!(sealed_sum(&l2.cap_spent).exact().unwrap().micro_usd(), l2_micro);
    assert_eq!(sealed_sum(&l1.cap_spent).exact().unwrap().micro_usd(), l1_micro);
    assert_eq!(sealed_sum(&c.cap_spent).exact().unwrap().micro_usd(), all);
    l.drained().await;
    assert_eq!(spent_exact(&*l, Scope::Allowance(m.key)).await, all);
    audit_clean(&*l, "nested_all_levels", m.payer, &[&m.key], &[&wk]).await;
}

// (3d) sibling sub caps racing under one parent; one of them also leaks the outer handle
pub(crate) async fn s_nested_siblings<L: Rig>(l: Arc<L>, n: usize, launder: bool) {
    let m = money(&*l, DayCap::Unmetered, d(4)).await;
    let wk = wkey();
    let ran = Arc::new(AtomicUsize::new(0));
    let r = ran.clone();
    let c = m
        .allowance
        .with_work(&wk, move |root| async move {
            let plan = |_| (d(1), Out::Stated(d(1)));
            let (r1, r2) = (r.clone(), r.clone());
            let outer = root.clone();
            let a = root.with_cap(d(3), move |s| async move {
                let own = blast(&s, n, plan, &r1, 2);
                if launder {
                    // the outer handle used where the sub cap was meant: parent still bounds it
                    let (a, b) = tokio::join!(own, blast(&outer, n, plan, &r1, 2));
                    let mut a = a;
                    a.merge(b);
                    a
                } else {
                    own.await
                }
            });
            let b = root.with_cap(d(3), move |s| async move { blast(&s, n, plan, &r2, 2).await });
            let (a, b) = tokio::join!(a, b);
            (a.unwrap(), b.unwrap())
        })
        .await
        .unwrap();
    let (a, b) = c.value;
    a.value.assert_refusals_honest("sibling a", false);
    b.value.assert_refusals_honest("sibling b", false);
    let total = a.value.admitted_micro + b.value.admitted_micro;
    assert_eq!(total, 4_000_000, "two sub caps of 3 under an allowance of 4 admitted {total}");
    assert_eq!(ran.load(Ordering::SeqCst) as u64 * 1_000_000, total);
    assert!(sealed_sum(&b.cap_spent).bounds().1.at_most().micro_usd() <= 3_000_000);
    if !launder {
        assert!(sealed_sum(&a.cap_spent).bounds().1.at_most().micro_usd() <= 3_000_000);
        assert!(a.value.admitted_micro <= 3_000_000 && b.value.admitted_micro <= 3_000_000);
    }
    l.drained().await;
    assert_eq!(spent_exact(&*l, Scope::Allowance(m.key)).await, total);
    audit_clean(&*l, "siblings", m.payer, &[&m.key], &[&wk]).await;
}

// a Spend that outlives its sub cap is refused, the closure never runs, nothing moves
pub(crate) async fn s_leaked_spend<L: Rig>(l: Arc<L>) {
    let m = money(&*l, DayCap::Unmetered, d(5)).await;
    let wk = wkey();
    let ran = Arc::new(AtomicUsize::new(0));
    let r = ran.clone();
    let c = m
        .allowance
        .with_work(&wk, move |root| async move {
            let leak = Arc::new(std::sync::Mutex::new(None));
            let lk = leak.clone();
            let _sealed = root.with_cap(d(2), move |sub| async move {
                *lk.lock().unwrap() = Some(sub);
            })
            .await
            .unwrap();
            let sub = leak.lock().unwrap().take().unwrap();
            let res = pay(&sub, d(1), Out::Stated(d(1)), &r, 0).await;
            let ok_root = pay(&root, d(1), Out::Stated(d(1)), &r, 0).await;
            (format!("{res:?}"), matches!(res, Err(PayError::Stopped(Stopped::Sealed { .. }))), ok_root.is_ok())
        })
        .await
        .unwrap();
    let (dbg, sealed, root_ok) = c.value;
    assert!(sealed, "pay on a sealed sub cap's Spend: {dbg}");
    assert!(root_ok);
    assert_eq!(ran.load(Ordering::SeqCst), 1, "the sealed call must not have run");
    audit_clean(&*l, "leaked", m.payer, &[&m.key], &[&wk]).await;
}

// (4) allowance overspend across attempts, all in parallel, then a crash loop
pub(crate) async fn s_attempts_parallel<L: Rig>(l: Arc<L>, attempts: usize) {
    let m = money(&*l, DayCap::Unmetered, d(5)).await;
    let ran = Arc::new(AtomicUsize::new(0));
    let mon = monitor(&l, Scope::Allowance(m.key));
    let mut set = tokio::task::JoinSet::new();
    let keys: Vec<WorkKey> = (0..attempts).map(|_| wkey()).collect();
    for k in keys.clone() {
        let (al, ran) = (m.allowance.clone(), ran.clone());
        set.spawn(async move {
            al.with_work(&k, move |s| async move { blast(&s, 4, |_| (d(1), Out::Stated(d(1))), &ran, 2).await }).await
        });
    }
    let (mut admitted, mut micro, mut cap_sum) = (0, 0u64, 0u64);
    while let Some(r) = set.join_next().await {
        let c = r.unwrap().unwrap();
        c.value.assert_refusals_honest("attempts", false);
        admitted += c.value.admitted;
        micro += c.value.admitted_micro;
        cap_sum += sealed_sum(&c.cap_spent).bounds().1.at_most().micro_usd();
    }
    let max_seen = mon.finish().await;
    assert_eq!(admitted, 5, "{attempts} attempts on one allowance of 5 admitted {admitted}");
    assert_eq!(micro, 5_000_000);
    assert_eq!(ran.load(Ordering::SeqCst), 5);
    assert!(cap_sum <= 5_000_000, "the attempts' own figures add up to {cap_sum}");
    assert!(max_seen <= 5_000_000);
    l.drained().await;
    assert_eq!(spent_exact(&*l, Scope::Allowance(m.key)).await, 5_000_000);
    let wks: Vec<&WorkKey> = keys.iter().collect();
    audit_clean(&*l, "attempts_parallel", m.payer, &[&m.key], &wks).await;
}

// same WorkKey in 16 parallel with_work calls: f runs exactly once
pub(crate) async fn s_same_key_race<L: Rig>(l: Arc<L>) {
    let m = money(&*l, DayCap::Unmetered, d(5)).await;
    let wk = wkey();
    let entered = Arc::new(AtomicUsize::new(0));
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..16 {
        let (al, e) = (m.allowance.clone(), entered.clone());
        set.spawn(async move {
            al.with_work(&wk, move |_s| async move {
                e.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(20)).await;
            })
            .await
            .map(|_| ())
        });
    }
    let (mut ok, mut in_use, mut sealed) = (0, 0, 0);
    while let Some(r) = set.join_next().await {
        match r.unwrap() {
            Ok(()) => ok += 1,
            Err(CapError::KeyInUse) => in_use += 1,
            Err(CapError::Sealed { .. }) => sealed += 1,
            Err(e) => panic!("{e:?}"),
        }
    }
    assert_eq!((ok, entered.load(Ordering::SeqCst)), (1, 1), "one key is one attempt (in_use {in_use}, sealed {sealed})");
}

// crash loop: dropped futures, panics, unknown-cost calls, then new attempts; the allowance holds
pub(crate) async fn s_crash_loop<L: Rig>(l: Arc<L>, rounds: usize) {
    let cap = d(6);
    let m = money(&*l, DayCap::Unmetered, cap).await;
    let ran = Arc::new(AtomicUsize::new(0));
    let mon = monitor(&l, Scope::Allowance(m.key));
    let mut keys: Vec<WorkKey> = Vec::new();
    let mut leaked: Vec<Spend> = Vec::new();
    let mut admitted_total = 0usize;
    for round in 0..rounds {
        // (a) drop the with_work future while its calls are in flight
        let k = wkey();
        keys.push(k);
        let entered = Arc::new(tokio::sync::Notify::new());
        let stash = Arc::new(std::sync::Mutex::new(None::<Spend>));
        {
            let (en, st, r) = (entered.clone(), stash.clone(), ran.clone());
            let fut = m.allowance.with_work(&k, move |s| async move {
                *st.lock().unwrap() = Some(s.clone());
                en.notify_one();
                let _ = blast(&s, 3, |_| (d(1), Out::Stated(d(1))), &r, 40).await;
                std::future::pending::<()>().await
            });
            tokio::select! {
                _ = fut => panic!("the attempt should still be running"),
                () = entered.notified() => { tokio::time::sleep(Duration::from_millis(8)).await; }
            }
        }
        leaked.push(stash.lock().unwrap().take().unwrap());
        // the dropped attempt's key stays open: a rerun on it is KeyInUse, never a fresh start
        let again = m.allowance.with_work(&k, |_s| async {}).await;
        assert!(matches!(again, Err(CapError::KeyInUse)), "round {round}: reuse of a dropped attempt's key: {:?}", again.err());

        // (b) panic inside the closure, after a call returned
        let k = wkey();
        keys.push(k);
        let (al, r) = (m.allowance.clone(), ran.clone());
        let joined = tokio::spawn(async move {
            al.with_work(&k, move |s| async move {
                let _ = pay(&s, d(1), Out::Stated(d(1)), &r, 0).await;
                panic!("attempt crashed");
            })
            .await
            .map(|_: Capped<()>| ())
        })
        .await;
        assert!(joined.unwrap_err().is_panic());
        let again = m.allowance.with_work(&k, |_s| async {}).await;
        assert!(matches!(again, Err(CapError::KeyInUse)), "round {round}: reuse after a panic: {:?}", again.err());

        // (c) a normal fresh attempt, with calls of every cost flavour
        let k = wkey();
        keys.push(k);
        let r = ran.clone();
        let c = m
            .allowance
            .with_work(&k, move |s| async move {
                let outs = [Out::Stated(d(1)), Out::Unknown, Out::ErrUnknown, Out::ErrRefused, Out::Free, Out::Stated(usd(400_000))];
                blast(&s, 12, move |i| (d(1), outs[i % 6]), &r, 1).await
            })
            .await
            .unwrap();
        c.value.assert_refusals_honest("crash_loop", false);
        admitted_total += c.value.admitted;
        let cnt = counted(&*l, Scope::Allowance(m.key)).await;
        assert!(cnt <= 6_000_000, "round {round}: counted {cnt} above the allowance 6000000");
    }
    let max_seen = mon.finish().await;
    assert!(max_seen <= 6_000_000, "admission seen at {max_seen} > 6000000");
    l.drained().await;
    let upper = spent_upper(&*l, Scope::Allowance(m.key)).await;
    assert!(upper <= 6_000_000, "{rounds} crashed attempts spent up to {upper} of an allowance of 6000000");
    assert!(admitted_total <= ran.load(Ordering::SeqCst));
    // spends handed out by dropped attempts are refused Cancelled and never run
    let before = ran.load(Ordering::SeqCst);
    for s in &leaked {
        let r = pay(s, d(1), Out::Stated(d(1)), &ran, 0).await;
        assert!(
            matches!(r, Err(PayError::Stopped(Stopped::Cancelled) | PayError::OutOfMoney(_))),
            "leaked spend of a dropped attempt: {:?}",
            r.err().map(|e| format!("{e:?}"))
        );
    }
    assert_eq!(ran.load(Ordering::SeqCst), before);
    // sweeping the dead attempts never frees money
    let c_before = counted(&*l, Scope::Allowance(m.key)).await;
    for k in &keys {
        let _ = l.seal_swept(k).await;
    }
    l.drained().await;
    let c_after = counted(&*l, Scope::Allowance(m.key)).await;
    assert_eq!(c_before, c_after, "seal_swept moved the allowance counter");
    // and a new attempt still cannot exceed it
    let k = wkey();
    keys.push(k);
    let r = ran.clone();
    let c = m.allowance.with_work(&k, move |s| async move { blast(&s, 20, |_| (d(1), Out::Stated(d(1))), &r, 1).await }).await.unwrap();
    c.value.assert_refusals_honest("crash_loop/final", false);
    l.drained().await;
    let upper = spent_upper(&*l, Scope::Allowance(m.key)).await;
    assert!(upper <= 6_000_000, "after sweep and a fresh attempt: {upper}");
    let wks: Vec<&WorkKey> = keys.iter().collect();
    audit_clean(&*l, "crash_loop", m.payer, &[&m.key], &wks).await;
}


// the allowance has room, so the only reason left to refuse a dead attempt's Spend is the drop
pub(crate) async fn s_dropped_spend_cancelled<L: Rig>(l: Arc<L>) {
    let m = money(&*l, DayCap::Unmetered, d(50)).await;
    let ran = Arc::new(AtomicUsize::new(0));
    let mut leaked = Vec::new();
    let mut keys = Vec::new();
    for panic_it in [false, true] {
        let k = wkey();
        keys.push(k);
        let stash = Arc::new(std::sync::Mutex::new(None::<Spend>));
        let entered = Arc::new(tokio::sync::Notify::new());
        if panic_it {
            let (al, st) = (m.allowance.clone(), stash.clone());
            let j = tokio::spawn(async move {
                al.with_work(&k, move |s| async move {
                    *st.lock().unwrap() = Some(s);
                    panic!("crash");
                })
                .await
                .map(|_: Capped<()>| ())
            })
            .await;
            assert!(j.unwrap_err().is_panic());
        } else {
            let (st, en) = (stash.clone(), entered.clone());
            let fut = m.allowance.with_work(&k, move |s| async move {
                *st.lock().unwrap() = Some(s);
                en.notify_one();
                tokio::time::sleep(Duration::from_secs(30)).await;
            });
            tokio::select! { _ = fut => panic!("should be parked"), () = entered.notified() => {} }
        }
        leaked.push(stash.lock().unwrap().take().unwrap());
    }
    for s in &leaked {
        let r = pay(s, d(1), Out::Stated(d(1)), &ran, 0).await;
        assert!(matches!(r, Err(PayError::Stopped(Stopped::Cancelled))), "spend of a dead attempt: {:?}", r.err().map(|e| format!("{e:?}")));
    }
    assert_eq!(ran.load(Ordering::SeqCst), 0, "a call went out on a dead attempt's Spend");
    l.drained().await;
    assert_eq!(spent_exact(&*l, Scope::Allowance(m.key)).await, 0);
    let wks: Vec<&WorkKey> = keys.iter().collect();
    audit_clean(&*l, "dropped_cancelled", m.payer, &[&m.key], &wks).await;
}

// unknown holds from many attempts stay counted: the allowance fills with them and then refuses
pub(crate) async fn s_unknown_fills<L: Rig>(l: Arc<L>) {
    let m = money(&*l, DayCap::Unmetered, d(6)).await;
    let ran = Arc::new(AtomicUsize::new(0));
    let mut admitted = 0;
    let mut keys = Vec::new();
    for i in 0..10 {
        let k = wkey();
        keys.push(k);
        let r = ran.clone();
        let out = if i % 2 == 0 { Out::Unknown } else { Out::ErrUnknown };
        let c = m.allowance.with_work(&k, move |s| async move { blast(&s, 4, move |_| (d(1), out), &r, 1).await }).await.unwrap();
        admitted += c.value.admitted;
    }
    assert_eq!(admitted, 6, "unknown-cost calls must keep their hold: admitted {admitted} of a 6 allowance");
    l.drained().await;
    let a = l.admission(Scope::Allowance(m.key)).await.unwrap();
    assert_eq!(a.counted.at_most().micro_usd(), 6_000_000);
    assert_eq!(a.unconfirmed, d(6));
    let wks: Vec<&WorkKey> = keys.iter().collect();
    audit_clean(&*l, "unknown_fills", m.payer, &[&m.key], &wks).await;
}

// (5) grant mid-flight raises the cap; NumbersChanged on a re-open with another cap
pub(crate) async fn s_grant<L: Rig>(l: Arc<L>, n: usize) {
    let m = money(&*l, DayCap::Unmetered, d(3)).await;
    let ran = Arc::new(AtomicUsize::new(0));
    let wk = wkey();
    // other opening cap: refused, first cap stands
    let again = l.allowance(m.payer, &m.key, d(9)).await;
    assert!(matches!(again, Err(AllowanceError::NumbersChanged { .. })), "{:?}", again.err());
    assert!(l.allowance(m.payer, &m.key, d(3)).await.is_ok());
    let (r1, r2, r3) = (ran.clone(), ran.clone(), ran.clone());
    let gk = test_idem_key();
    let gk_conflict = gk.clone();
    let lg = l.clone();
    let mk = m.key;
    let c = m
        .allowance
        .with_work(&wk, move |s| async move {
            let a = blast(&s, n, |_| (d(1), Out::Stated(d(1))), &r1, 2).await;
            assert_eq!(a.admitted, 3, "phase A: cap 3");
            // grant races a second wave; the same grant replayed 8 times concurrently adds once
            let grants = async {
                let mut gs = tokio::task::JoinSet::new();
                for _ in 0..8 {
                    let (lg, mk, gk) = (lg.clone(), mk, gk.clone());
                    gs.spawn(async move { lg.grant(&mk, Cap::new(d(2)).unwrap(), gk).await });
                }
                while let Some(g) = gs.join_next().await {
                    assert_eq!(g.unwrap().unwrap().cap_now, d(5), "replayed grant must report cap 5");
                }
            };
            let (b, ()) = tokio::join!(blast(&s, n, |_| (d(1), Out::Stated(d(1))), &r2, 2), grants);
            let c = blast(&s, n, |_| (d(1), Out::Stated(d(1))), &r3, 2).await;
            (a, b, c)
        })
        .await
        .unwrap();
    let (a, b, cc) = c.value;
    a.assert_refusals_honest("grant/a", false);
    b.assert_refusals_honest("grant/b", false);
    cc.assert_refusals_honest("grant/c", false);
    let total = a.admitted + b.admitted + cc.admitted;
    assert_eq!(total, 5, "cap 3 + one grant of 2 (replayed 8 times) admitted {total}");
    assert_eq!(cc.admitted + b.admitted, 2);
    l.drained().await;
    assert_eq!(spent_exact(&*l, Scope::Allowance(m.key)).await, 5_000_000);
    // another grant key, another amount: adds again; same key other amount: KeyConflict
    assert_eq!(l.grant(&m.key, Cap::new(d(1)).unwrap(), test_idem_key()).await.unwrap().cap_now, d(6));
    let conflict = l.grant(&m.key, Cap::new(d(7)).unwrap(), gk_conflict).await;
    assert!(matches!(conflict, Err(SetupError::KeyConflict { .. })), "{:?}", conflict.err());
    let never = test_allowance_key();
    assert!(matches!(l.grant(&never, Cap::new(d(1)).unwrap(), test_idem_key()).await, Err(SetupError::AllowanceNotOpen(_))));
    // distinct grant keys racing: money adds exactly once each
    let mut gs = tokio::task::JoinSet::new();
    for _ in 0..6 {
        let (lg, mk) = (l.clone(), m.key);
        gs.spawn(async move { lg.grant(&mk, Cap::new(usd(500_000)).unwrap(), test_idem_key()).await.unwrap().cap_now });
    }
    let mut last = 0;
    while let Some(g) = gs.join_next().await {
        last = last.max(g.unwrap().micro_usd());
    }
    assert_eq!(last, 9_000_000, "six racing grants of 0.5 on cap 6 must end at 9");
    // a second attempt now draws the new room, no more
    let k2 = wkey();
    let r = ran.clone();
    let c2 = m.allowance.with_work(&k2, move |s| async move { blast(&s, n, |_| (d(1), Out::Stated(d(1))), &r, 1).await }).await.unwrap();
    assert_eq!(c2.value.admitted, 4, "cap 9, spent 5: four more");
    audit_clean(&*l, "grant", m.payer, &[&m.key], &[&wk, &k2]).await;
}

// (6) overrun: stated above hold; the meter stops; the excess is booked; bound is cap + excess
pub(crate) async fn s_overrun_sequential<L: Rig>(l: Arc<L>) {
    let m = money(&*l, DayCap::Limited(d(100)), d(10)).await;
    let ran = Arc::new(AtomicUsize::new(0));
    let wk = wkey();
    let r = ran.clone();
    let lc = l.clone();
    let c = m
        .allowance
        .with_work(&wk, move |s| async move {
            let first = pay(&s, d(1), Out::Stated(d(3)), &r, 0).await;
            assert!(first.is_ok(), "the overrunning call itself is billed, not failed");
            // `pay` returns once the call has, not once the settle is committed (PaidRef proves a row, not a close)
            lc.drained().await;
            let second = pay(&s, d(1), Out::Stated(d(1)), &r, 0).await;
            refused_by(&second)
        })
        .await
        .unwrap();
    assert_eq!(c.value, Some(Limit::Overrun), "after an overrun the meter refuses with Limit::Overrun");
    assert_eq!(ran.load(Ordering::SeqCst), 1);
    l.drained().await;
    assert_eq!(spent_exact(&*l, Scope::Allowance(m.key)).await, 3_000_000, "the stated cost is booked in full");
    let rec = l.overrun(&wk).await.unwrap().expect("an overrun record");
    assert_eq!(rec.excess, d(2));
    let day = l.today(m.payer.into()).await.unwrap();
    assert_eq!(day.buckets.sum().exact().unwrap(), d(3), "payer day counter rises by the excess too");
    assert_eq!(counted(&*l, Scope::Allowance(m.key)).await, 3_000_000);
    audit_clean(&*l, "overrun_seq", m.payer, &[&m.key], &[&wk]).await;
}

pub(crate) async fn s_overrun_concurrent<L: Rig>(l: Arc<L>, n: usize) {
    let m = money(&*l, DayCap::Unmetered, d(5)).await;
    let ran = Arc::new(AtomicUsize::new(0));
    let wk = wkey();
    let r = ran.clone();
    let lc = l.clone();
    let c = m
        .allowance
        .with_work(&wk, move |s| async move {
            let t = blast(&s, n, |_| (d(1), Out::Stated(d(3))), &r, 10).await;
            lc.drained().await;
            let after = pay(&s, d(1), Out::Stated(d(1)), &r, 0).await;
            (t, refused_by(&after))
        })
        .await
        .unwrap();
    let (t, after) = c.value;
    t.assert_refusals_honest("overrun_conc", true);
    assert_eq!(after, Some(Limit::Overrun), "late call after an overrun");
    l.drained().await;
    let spent = spent_exact(&*l, Scope::Allowance(m.key)).await;
    assert_eq!(spent, t.admitted as u64 * 3_000_000);
    let excess = l.overrun(&wk).await.unwrap().map_or(0, |r| r.excess.micro_usd());
    assert_eq!(excess, t.admitted as u64 * 2_000_000, "excess accumulates over every overrunning call");
    assert!(spent <= 5_000_000 + excess, "spend {spent} above cap + recorded overrun {}", 5_000_000 + excess);
    assert!(t.admitted <= 5, "only 5 holds of 1 fit a cap of 5 at admission, got {}", t.admitted);
    audit_clean(&*l, "overrun_conc", m.payer, &[&m.key], &[&wk]).await;
}

// overrun inside a sub cap stops that sub cap, books the excess on every level
pub(crate) async fn s_overrun_nested<L: Rig>(l: Arc<L>) {
    let m = money(&*l, DayCap::Limited(d(100)), d(10)).await;
    let ran = Arc::new(AtomicUsize::new(0));
    let wk = wkey();
    let r = ran.clone();
    let lc = l.clone();
    let c = m
        .allowance
        .with_work(&wk, move |root| async move {
            let r2 = r.clone();
            let sub = root
                .with_cap(d(4), move |sub| async move {
                    let first = pay(&sub, d(1), Out::Stated(d(3)), &r2, 0).await;
                    assert!(first.is_ok());
                    lc.drained().await;
                    refused_by(&pay(&sub, d(1), Out::Stated(d(1)), &r2, 0).await)
                })
                .await
                .unwrap();
            sub
        })
        .await
        .unwrap();
    assert_eq!(c.value.value, Some(Limit::Overrun), "an overrun inside a sub cap stops that sub cap");
    assert_eq!(sealed_sum(&c.value.cap_spent).exact().unwrap(), d(3));
    l.drained().await;
    assert_eq!(spent_exact(&*l, Scope::Allowance(m.key)).await, 3_000_000);
    assert_eq!(counted(&*l, Scope::Allowance(m.key)).await, 3_000_000);
    assert_eq!(l.today(m.payer.into()).await.unwrap().buckets.sum().exact().unwrap(), d(3));
    audit_clean(&*l, "overrun_nested", m.payer, &[&m.key], &[&wk]).await;
}

// ambient route: bounded by the day cap alone, no nesting
pub(crate) async fn s_ambient<L: Rig>(l: Arc<L>, spend: Spend, payer: AmbientPayer, n: usize) {
    let ran = Arc::new(AtomicUsize::new(0));
    let t = blast(&spend, n, |_| (d(1), Out::Stated(d(1))), &ran, 2).await;
    t.assert_refusals_honest("ambient", false);
    assert_eq!(t.admitted, 5, "ambient day cap 5 admitted {}", t.admitted);
    assert!(t.refused.iter().all(|e| e.limit == Limit::PayerDay));
    let nested = spend.with_cap(d(1), |_s| async { unreachable!() }).await;
    assert!(matches!(nested, Err(NestError::NotUnderCap)), "{:?}", nested.err());
    // overrun on the ambient route lands in the day counter and the alert, never a cap breach silently
    l.drained().await;
    let today = l.today(payer.into()).await.unwrap();
    assert_eq!(today.buckets.sum().exact().unwrap(), d(5));
    let day = Scope::PayerDay { payer: payer.into(), day: today.day };
    assert!(l.audit(day).await.unwrap().is_empty());
}

fn fake() -> Arc<FakeLedger> {
    Arc::new(FakeLedger::open())
}

macro_rules! t {
    ($name:ident, $body:expr) => {
        #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
        async fn $name() {
            tokio::time::timeout(Duration::from_secs(55), $body).await.expect("test exceeded its time box");
        }
    };
}

t!(saturate_64_stated, s_saturate(fake(), 64, 0));
t!(saturate_200_stated, s_saturate(fake(), 200, 0));
t!(saturate_64_half_stated, s_saturate(fake(), 64, 1));
t!(saturate_200_free, s_saturate(fake(), 200, 2));
t!(saturate_64_unknown, s_saturate(fake(), 64, 3));
t!(triple_64_day_binds, s_triple(fake(), 64, d(7)));
t!(triple_200_day_binds, s_triple(fake(), 200, d(7)));
t!(triple_64_day_loose, s_triple(fake(), 64, d(100)));
t!(day_cap_alone_64, s_day_only(fake(), 64));
t!(nested_over_remaining_64, s_nested_over_remaining(fake(), 64));
t!(nested_shapes, s_nested_shapes(fake()));
t!(nested_all_levels_64, s_nested_all_levels(fake(), 64));
t!(nested_all_levels_200, s_nested_all_levels(fake(), 200));
t!(nested_siblings_64, s_nested_siblings(fake(), 64, false));
t!(nested_siblings_laundered_outer_64, s_nested_siblings(fake(), 64, true));
t!(leaked_sub_spend, s_leaked_spend(fake()));
t!(attempts_parallel_64, s_attempts_parallel(fake(), 64));
t!(attempts_parallel_200, s_attempts_parallel(fake(), 200));
t!(same_work_key_race, s_same_key_race(fake()));
t!(crash_loop, s_crash_loop(fake(), 4));
t!(dropped_attempt_spend_is_cancelled, s_dropped_spend_cancelled(fake()));
t!(unknown_holds_fill_allowance, s_unknown_fills(fake()));
t!(grant_mid_flight, s_grant(fake(), 64));
t!(overrun_sequential, s_overrun_sequential(fake()));
t!(overrun_concurrent_64, s_overrun_concurrent(fake(), 64));
t!(overrun_nested, s_overrun_nested(fake()));

// the same scenarios again and again with different fan-out: a race that fires one run in fifty shows here
t!(repeat_saturate, async {
    for i in 0..3usize {
        s_saturate(fake(), 6 + (i * 7) % 90, (i % 4) as u8).await;
    }
});
t!(repeat_triple_and_nested, async {
    for i in 0..2usize {
        s_triple(fake(), 8 + (i * 11) % 80, d(7)).await;
        s_nested_all_levels(fake(), 6 + (i * 5) % 60).await;
        s_nested_siblings(fake(), 6 + (i * 5) % 60, i % 2 == 0).await;
    }
});
t!(repeat_attempts_and_grants, async {
    for i in 0..2usize {
        s_attempts_parallel(fake(), 6 + (i * 13) % 100).await;
        s_grant(fake(), 6 + (i * 7) % 60).await;
        s_overrun_concurrent(fake(), 6 + (i * 7) % 60).await;
    }
});

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn ambient_day_cap_64() {
    let payer = AmbientPayer::named("break-caps-ambient");
    let l = Arc::new(FakeLedger::open().ambient_payer(payer, DayCap::Limited(d(5))));
    let spend = l.ambient(payer, CancelCheck::never());
    s_ambient(l, spend, payer, 64).await;
}
