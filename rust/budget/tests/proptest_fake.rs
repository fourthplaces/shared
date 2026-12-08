//! Random sequences of paid calls, faults, cancels, crashes, retries and sweeps against the fake
//! (R81): after ANY sequence the counters equal the sum of the rows, the cap held, a keyed call
//! dispatched at most once, the ALLOWANCE bound held across any number of attempts (each under a
//! fresh key, some ending in an out-of-money refusal), and the ledger agrees with what every
//! caller was told.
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

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use budget::fakes::{FakeLedger, Op, Script};
use budget::ledger::{
    Abandon, Admin, CapLedger, Charge, DayCap, DayReads, Reads, Scope, Sweeps, WorkKey,
};
use budget::{
    CallCost, Effect, FailCost, Hold, LedgerFault, Metered, MeteredErr, NotActedOn, Once, PayError,
    Price, Repeatable, ReservationId, Usd,
};
use proptest::prelude::*;

const REFUSED: NotActedOn = NotActedOn::documented("test vendor", "proptest: a refusal that did nothing");
const CAP_MICRO: u64 = 1_000_000;
/// The allowance's cap: attempts together never count more than this plus their own overrun.
const ALLOWANCE_MICRO: u64 = 600_000;

#[derive(Debug, Clone, Copy)]
enum CostK {
    Stated(u32),
    AtPrice(u32),
    Free,
    Unknown,
    StatedZero,
}

#[derive(Debug, Clone, Copy)]
enum FailK {
    Stated(u32),
    Free,
    Unknown,
}

#[derive(Debug, Clone)]
enum Step {
    Pay {
        hold: u32,
        cost: CostK,
    },
    PayErr {
        hold: u32,
        fail: FailK,
    },
    Once {
        key: u8,
        hold: u32,
        cost: CostK,
        fail: Option<FailK>,
    },
    Cancel {
        hold: u32,
    },
    FailSettle {
        times: u8,
    },
    Crash,
    Advance {
        secs: u32,
    },
    Sweep,
    /// One attempt on the shared allowance under a fresh key: these calls, in order, stopping at
    /// the first refusal.
    Attempt {
        calls: Vec<(u32, CostK)>,
    },
}

fn micro(n: u64) -> Usd {
    Usd::from_micro_usd(n).unwrap()
}

fn price(n: u32) -> Price {
    Price::new(micro(n as u64)).unwrap()
}

fn hold_of(n: u32) -> Hold {
    Hold::from(price(n))
}

impl CostK {
    fn cost(self) -> CallCost {
        match self {
            CostK::Stated(c) => CallCost::stated(micro(c as u64)),
            CostK::AtPrice(c) => CallCost::at_price(price(c)),
            CostK::Free => CallCost::free(),
            CostK::Unknown | CostK::StatedZero => CallCost::unknown(),
        }
    }

    /// What the ledger must say once the dust settles, given the hold.
    fn expect(self, hold: u32) -> Charge {
        match self {
            CostK::Stated(c) | CostK::AtPrice(c) => Charge::Stated(micro(c as u64)),
            CostK::Free => Charge::Stated(Usd::ZERO),
            CostK::Unknown | CostK::StatedZero => Charge::Unknown {
                bound: hold_of(hold),
            },
        }
    }
}

impl FailK {
    fn cost(self) -> FailCost {
        match self {
            FailK::Stated(c) => FailCost::stated(micro(c as u64)),
            FailK::Free => FailCost::not_acted_on(REFUSED),
            FailK::Unknown => FailCost::unknown(),
        }
    }

    fn expect(self, hold: u32) -> Charge {
        match self {
            FailK::Stated(c) => Charge::Stated(micro(c as u64)),
            FailK::Free => Charge::Stated(Usd::ZERO),
            FailK::Unknown => Charge::Unknown {
                bound: hold_of(hold),
            },
        }
    }
}

#[derive(Debug)]
struct Chat(CallCost);
impl Metered for Chat {
    type Kind = Repeatable;
    fn cost(&self) -> CallCost {
        self.0
    }
}
#[derive(Debug)]
struct Sms(CallCost);
impl Metered for Sms {
    type Kind = Effect;
    fn cost(&self) -> CallCost {
        self.0
    }
}
#[derive(Debug)]
struct Wire(FailCost);
impl MeteredErr for Wire {
    fn cost(&self) -> FailCost {
        self.0
    }
}

fn cost_k() -> impl Strategy<Value = CostK> {
    prop_oneof![
        (1u32..=300_000).prop_map(CostK::Stated),
        (1u32..=300_000).prop_map(CostK::AtPrice),
        Just(CostK::Free),
        Just(CostK::Unknown),
        Just(CostK::StatedZero),
    ]
}

fn fail_k() -> impl Strategy<Value = FailK> {
    prop_oneof![
        (1u32..=300_000).prop_map(FailK::Stated),
        Just(FailK::Free),
        Just(FailK::Unknown)
    ]
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        4 => (1u32..=300_000, cost_k()).prop_map(|(hold, cost)| Step::Pay { hold, cost }),
        2 => (1u32..=300_000, fail_k()).prop_map(|(hold, fail)| Step::PayErr { hold, fail }),
        3 => (0u8..4, 1u32..=300_000, cost_k(), proptest::option::of(fail_k()))
            .prop_map(|(key, hold, cost, fail)| Step::Once { key, hold, cost, fail }),
        1 => (1u32..=300_000).prop_map(|hold| Step::Cancel { hold }),
        1 => (1u8..4).prop_map(|times| Step::FailSettle { times }),
        1 => Just(Step::Crash),
        1 => (0u32..4_000).prop_map(|secs| Step::Advance { secs }),
        1 => Just(Step::Sweep),
        3 => proptest::collection::vec((1u32..=300_000, cost_k()), 1..8)
            .prop_map(|calls| Step::Attempt { calls }),
    ]
}

/// What a caller was told, to compare with what the ledger says.
struct Told {
    id: budget::PaidRef,
    expect: Charge,
}

async fn run(steps: Vec<Step>) {
    let fake = FakeLedger::capped(micro(CAP_MICRO));
    let payer_spend = fake.paying();
    let payer = budget::fakes::test_payer();
    fake.create_payer(payer, DayCap::Unmetered).await.unwrap();
    let akey = budget::fakes::test_allowance_key();
    let allowance = fake
        .allowance(payer, &akey, micro(ALLOWANCE_MICRO))
        .await
        .unwrap();
    let mut attempt_overrun: u64 = 0;
    let dispatches: Arc<Mutex<HashMap<u8, usize>>> = Arc::default();
    let keys: Vec<ReservationId> = (0..4).map(|_| budget::fakes::test_key()).collect();
    let mut told: Vec<Told> = Vec::new();
    let mut max_hold_overrun: u64 = 0;
    let mut unsettled_keys: HashMap<u8, ()> = HashMap::new();

    for s in steps {
        match s {
            Step::Pay { hold, cost } => {
                let r = payer_spend
                    .pay(price(hold), move || async move {
                        Ok::<_, Wire>(Chat(cost.cost()))
                    })
                    .await;
                if let Ok(b) = r {
                    told.push(Told {
                        id: b.paid_ref,
                        expect: cost.expect(hold),
                    });
                    if let CostK::Stated(c) | CostK::AtPrice(c) = cost {
                        max_hold_overrun += (c as u64).saturating_sub(hold as u64);
                    }
                }
            }
            Step::PayErr { hold, fail } => {
                let r = payer_spend
                    .pay(price(hold), move || async move {
                        Err::<Chat, _>(Wire(fail.cost()))
                    })
                    .await;
                if let Err(PayError::Call { paid_ref, .. }) = r {
                    told.push(Told {
                        id: paid_ref,
                        expect: fail.expect(hold),
                    });
                    if let FailK::Stated(c) = fail {
                        max_hold_overrun += (c as u64).saturating_sub(hold as u64);
                    }
                }
            }
            Step::Once {
                key,
                hold,
                cost,
                fail,
            } => {
                let k = keys[key as usize];
                let d = dispatches.clone();
                let r = payer_spend
                    .pay_once(k, price(hold), move || async move {
                        *d.lock().unwrap().entry(key).or_default() += 1;
                        match fail {
                            Some(f) => Err(Wire(f.cost())),
                            None => Ok(Sms(cost.cost())),
                        }
                    })
                    .await;
                match r {
                    Ok(Once::Sent(b)) => {
                        let expect = match fail {
                            Some(f) => f.expect(hold),
                            None => cost.expect(hold),
                        };
                        // the first send under a key is the only one told; a later success is impossible
                        told.push(Told {
                            id: b.paid_ref,
                            expect,
                        });
                        unsettled_keys.insert(key, ());
                        if let (None, CostK::Stated(c) | CostK::AtPrice(c)) = (fail, cost) {
                            max_hold_overrun += (c as u64).saturating_sub(hold as u64);
                        }
                    }
                    Err(PayError::Call { paid_ref, .. }) => {
                        let f = fail.expect("an Err result came from a failing closure");
                        told.push(Told {
                            id: paid_ref,
                            expect: f.expect(hold),
                        });
                        if let FailK::Stated(c) = f {
                            max_hold_overrun += (c as u64).saturating_sub(hold as u64);
                        }
                    }
                    Ok(Once::Skipped(_)) | Err(_) => {}
                }
            }
            Step::Cancel { hold } => {
                let spend = fake.ambient(
                    fake_default_payer(&fake),
                    budget::ledger::CancelCheck::from_fn(|| true),
                );
                let n = Arc::new(AtomicUsize::new(0));
                let n2 = n.clone();
                let r = spend
                    .pay(price(hold), move || async move {
                        n2.fetch_add(1, Ordering::SeqCst);
                        Ok::<_, Wire>(Chat(CallCost::free()))
                    })
                    .await;
                assert!(r.is_err());
                assert_eq!(
                    n.load(Ordering::SeqCst),
                    0,
                    "a cancelled call never dispatches"
                );
            }
            Step::FailSettle { times } => {
                for _ in 0..times {
                    fake.script(Script::FailNext {
                        op: Op::Settle,
                        fault: LedgerFault::Unavailable,
                    });
                }
            }
            Step::Attempt { calls } => {
                let key = WorkKey::from(uuid::Uuid::new_v4());
                let report = allowance
                    .with_work(&key, async |spend| {
                        let mut got = Vec::new();
                        for (hold, cost) in calls {
                            match spend
                                .pay(price(hold), move || async move {
                                    Ok::<_, Wire>(Chat(cost.cost()))
                                })
                                .await
                            {
                                Ok(b) => got.push((b.paid_ref, hold, cost)),
                                Err(_) => break,
                            }
                        }
                        got
                    })
                    .await
                    .unwrap();
                for (id, hold, cost) in report.value {
                    told.push(Told {
                        id,
                        expect: cost.expect(hold),
                    });
                    if let CostK::Stated(c) | CostK::AtPrice(c) = cost {
                        attempt_overrun += (c as u64).saturating_sub(hold as u64);
                    }
                }
            }
            Step::Crash => fake.crash(),
            Step::Advance { secs } => fake.clock().advance(Duration::from_secs(secs as u64)),
            Step::Sweep => {
                let floor = Duration::from_secs(1_800);
                fake.close_abandoned(Abandon::Ambient, floor, std::num::NonZeroU32::new(64).unwrap())
                    .await
                    .unwrap();
            }
        }
    }
    fake.flush().await;

    // 1. the counters equal the sum of the rows, every CHECK shape holds
    fake.assert_consistent();
    // 2. a keyed call is dispatched at most once per key
    for (k, n) in dispatches.lock().unwrap().iter() {
        assert!(*n <= 1, "key {k} dispatched {n} times");
    }
    // 3. the cap held: counted never exceeds the cap plus the overrun the callers' own numbers explain
    let t = fake.today(fake_default_payer(&fake).into()).await;
    if let Ok(t) = t {
        let counted = t.buckets.sum().bounds().1.at_most().micro_usd();
        // days roll over with Advance: only the current day's counters are bounded by this cap
        assert!(
            counted <= CAP_MICRO + max_hold_overrun,
            "counted {counted} crossed the cap {CAP_MICRO} (+{max_hold_overrun})"
        );
        // 4. the sum is honest: floor <= ceiling, and the buckets add up to every row
        let (floor, ceiling) = t.buckets.sum().bounds();
        assert!(floor.at_least() <= ceiling.at_most());
        let p = t.buckets.parts();
        assert_eq!(
            p.reservations,
            p.stated_calls
                + p.unclaimed_calls
                + p.free_calls
                + p.unknown_calls
                + p.held_calls
                + p.replayed_calls
                + p.voided_calls
        );
        assert_eq!(p.held_calls, 0, "nothing is left open after a flush");
    }
    // 5. the ledger agrees with what every caller was told (a crash's Unknown is corrected by the
    // late settle of the call that was in fact alive)
    for t in &told {
        let got = fake.charge_of(t.id).await;
        assert_eq!(got, t.expect, "{:?}", t.id);
    }
    // 6. the allowance bound held across every attempt, however each ended
    let counted = fake
        .admission(Scope::Allowance(akey))
        .await
        .unwrap()
        .counted.at_most()
        .micro_usd();
    assert!(
        counted <= ALLOWANCE_MICRO + attempt_overrun,
        "attempts together counted {counted} past the allowance {ALLOWANCE_MICRO} (+{attempt_overrun})"
    );
    let _ = unsettled_keys;
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 12, ..ProptestConfig::default() })]

    #[test]
    fn counters_cap_and_keys_survive_any_sequence(steps in proptest::collection::vec(step(), 1..40)) {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(run(steps));
    }
}

fn fake_default_payer(_fake: &FakeLedger) -> budget::ledger::AmbientPayer {
    budget::ledger::AmbientPayer::named("fake-default")
}
