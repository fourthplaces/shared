//! C59 and C60: nested caps share the seal, and the seal reads once under the locks. A child of
//! `caps` so the two files share its helpers without a `mod.rs` change.

use super::*;

// ---- C59 ---------------------------------------------------------------------------------------

pub(in crate::contract) async fn c59(fx: &Fixture) {
    limits_through_the_chain(fx).await;
    overrun_trips_only_the_leaf(fx).await;
    seals_share_the_family(fx).await;
    in_flight_nested_call_is_waited_for(fx).await;
    sweep_lists_the_family_once(fx).await;
    root_figure_counts_nested_once(fx).await;
    depth_and_exceeds_parent(fx).await;
    owner_survives_attempts_and_nesting(fx).await;
    nested_open_after_parent_seal(fx).await;
}

/// (a) every level refuses with its own limit, first full of meter leaf upward, allowance, day.
async fn limits_through_the_chain(fx: &Fixture) {
    let n = count();
    let payer = fx.capped_payer(DayCap::Limited(usd(1_000))).await;
    let (a, b) = (
        rig_for(fx, payer, usd(800)).await,
        rig_for(fx, payer, usd(800)).await,
    );
    let root = fx.engine.open_cap(a.aid, &key()).await.must();
    let l1 = fx.engine.open_nested(root, usd(600), None).await.must();
    let l2 = fx.engine.open_nested(l1, usd(300), None).await.must();
    let (s_root, s1, s2) = (fx.cap_spend(root), fx.cap_spend(l1), fx.cap_spend(l2));
    pay_stated(&s2, 250, 250, &n).await.must();
    let e = exhausted(pay_stated(&s2, 100, 100, &n).await);
    assert_eq!(
        (e.limit, e.cap),
        (Limit::Meter, usd(300)),
        "its own max"
    );
    pay_stated(&s1, 350, 350, &n).await.must();
    let e = exhausted(pay_stated(&s2, 50, 50, &n).await);
    assert_eq!(
        (e.limit, e.cap),
        (Limit::Meter, usd(600)),
        "room under its own max, but the cap above is full"
    );
    let e = exhausted(pay_stated(&s_root, 250, 250, &n).await);
    assert_eq!((e.limit, e.cap), (Limit::Allowance, usd(800)));
    let s_b = fx.cap_spend(fx.engine.open_cap(b.aid, &key()).await.must());
    let e = exhausted(pay_stated(&s_b, 500, 500, &n).await);
    assert_eq!(
        (e.limit, e.cap),
        (Limit::PayerDay, usd(1_000)),
        "another allowance of the same payer meets the day"
    );
    fx.flush().await;
    let day = Counted::PayerDay(payer.into(), today(fx));
    for (of, counted) in [
        (Counted::Meter(root), 600),
        (Counted::Meter(l1), 600),
        (Counted::Meter(l2), 250),
        (Counted::Allowance(a.aid), 600),
        (day, 600),
    ] {
        let got = fx.ledger.admission_at(of).await.must().counted.at_most();
        assert_eq!(got, usd(counted), "{of:?}: refusals moved nothing");
    }
}

/// (a, last half) an overrun is recorded on the leaf the call went through and stops only it.
async fn overrun_trips_only_the_leaf(fx: &Fixture) {
    let n = count();
    let u = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    let l1 = fx.engine.open_nested(u.root, usd(10_000), None).await.must();
    let l2 = fx.engine.open_nested(l1, usd(1_000), None).await.must();
    let (s_root, s1, s2) = (fx.cap_spend(u.root), fx.cap_spend(l1), fx.cap_spend(l2));
    pay_stated(&s2, 100, 400, &n).await.must();
    fx.flush().await;
    assert_eq!(fx.ledger.overrun_at(l2).await.must().must().excess, usd(300));
    assert!(fx.ledger.overrun_at(l1).await.must().is_none());
    assert!(fx.ledger.overrun_at(u.root).await.must().is_none());
    assert_eq!(
        exhausted(pay_stated(&s2, 1, 1, &n).await).limit,
        Limit::Overrun
    );
    pay_stated(&s1, 100, 100, &n)
        .await
        .must_with("the parent still admits");
    pay_stated(&s_root, 100, 100, &n)
        .await
        .must_with("the root still admits");
}

/// (b) the root's seal seals the family; a nested cap's own end seals it alone.
async fn seals_share_the_family(fx: &Fixture) {
    let n = count();
    let u = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    let l1 = fx.engine.open_nested(u.root, usd(10_000), None).await.must();
    let l1b = fx.engine.open_nested(u.root, usd(10_000), None).await.must();
    let l2 = fx.engine.open_nested(l1, usd(1_000), None).await.must();
    let (s_root, s1, s1b, s2) = (
        fx.cap_spend(u.root),
        fx.cap_spend(l1),
        fx.cap_spend(l1b),
        fx.cap_spend(l2),
    );
    pay_stated(&s2, 10, 7, &n).await.must();
    fx.flush().await;
    assert_eq!(
        sum_of(fx.engine.seal(l1).await.must()),
        fin(7),
        "the nested seal reads its own family"
    );
    let finished = Stopped::Sealed {
        reason: SealReason::Finished,
    };
    assert_eq!(stopped(pay_stated(&s1, 1, 1, &n).await), finished);
    assert_eq!(stopped(pay_stated(&s2, 1, 1, &n).await), finished);
    pay_stated(&s1b, 1, 1, &n)
        .await
        .must_with("a sibling is not sealed");
    pay_stated(&s_root, 1, 1, &n)
        .await
        .must_with("the root stays open");
    assert_eq!(
        fx.engine.open_nested(l1, usd(10), None).await.must_err(),
        NestError::Sealed {
            reason: SealReason::Finished
        }
    );
    fx.flush().await;
    let sum = sum_of(fx.engine.seal(u.root).await.must());
    assert_eq!(sum, fin(9));
    assert_eq!(stopped(pay_stated(&s1b, 1, 1, &n).await), finished);
    assert_eq!(stopped(pay_stated(&s_root, 1, 1, &n).await), finished);
    assert_eq!(
        sum_of(fx.engine.seal(u.root).await.must()),
        sum,
        "sealing twice reads the same figure"
    );
}

/// (c) a gated in-flight nested call is waited for by the nested seal and by the root's, and its
/// settled cost is in both sums; when the nested seal gives up, the root's still waits.
async fn in_flight_nested_call_is_waited_for(fx: &Fixture) {
    let n = count();
    let r = rig(fx, usd(1_000_000)).await;
    let (gate, runs) = (Arc::new(Notify::new()), count());
    let Capped {
        value: inner,
        cap_spent: spent,
    } = r
        .allowance
        .with_work(&key(), async |spend| {
            pay_stated(&spend, 100, 70, &n).await.must();
            spend
                .with_cap(usd(10_000), async |sub| {
                    let call = spawn_gated(&sub, 500, 450, &gate, &runs);
                    started(&runs).await;
                    release_after(&gate, 4);
                    call
                })
                .await
                .must()
        })
        .await
        .must();
    inner.value.done().await;
    assert_eq!(
        inner.cap_spent,
        Spent::Sealed(fin(450)),
        "the nested seal waited"
    );
    assert_eq!(
        spent,
        Spent::Sealed(fin(520)),
        "and the root's sum holds it too"
    );

    let r = rig(fx, usd(1_000_000)).await;
    let (gate, runs) = (Arc::new(Notify::new()), count());
    let Capped {
        value: inner,
        cap_spent: spent,
    } = r
        .allowance
        .with_work(&key(), async |spend| {
            let inner = spend
                .with_cap(usd(10_000), async |sub| {
                    let call = spawn_gated(&sub, 500, 450, &gate, &runs);
                    started(&runs).await;
                    call
                })
                .await
                .must();
            release_after(&gate, 4);
            inner
        })
        .await
        .must();
    inner.value.done().await;
    assert!(
        matches!(inner.cap_spent, Spent::Sealed(Sum::Open { open_calls: 1, .. })),
        "the nested seal gave up waiting: {:?}",
        inner.cap_spent
    );
    assert_eq!(
        spent,
        Spent::Sealed(fin(450)),
        "the root's seal waited for the same call"
    );
}

/// (d) a sweep of a root closes its nested caps' stale holds; the family is listed once.
async fn sweep_lists_the_family_once(fx: &Fixture) {
    let u = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    let kid = fx.engine.open_nested(u.root, usd(10_000), None).await.must();
    let held_root = admit(fx, &Route::Cap(u.root), 10).await;
    let held_kid = admit(fx, &Route::Cap(kid), 10).await;
    fx.clock.advance(Duration::from_secs(7_200));
    let floor = Duration::from_secs(3_600);
    let page = || Page { limit: nz(1_000), after: None };
    let listed = fx.ledger.stale_open_meters(floor, page()).await.must();
    let family: Vec<_> = listed
        .meters
        .iter()
        .filter(|s| s.key == u.key)
        .collect();
    let [one] = family.as_slice() else {
        panic!("the family must be listed once, got {family:?}")
    };
    assert_eq!((one.key, one.state), (u.key, MeterState::Open));
    assert_eq!(fx.ledger.seal_swept(&u.key).await, Ok(Applied::Now));
    let listed = fx.ledger.stale_open_meters(floor, page()).await.must();
    let family: Vec<_> = listed
        .meters
        .iter()
        .filter(|s| s.key == u.key)
        .collect();
    let [one] = family.as_slice() else {
        panic!("still once after the seal, got {family:?}")
    };
    assert_eq!(
        (one.key, one.state),
        (u.key, MeterState::Sealed(SealReason::Swept))
    );
    let swept = fx
        .ledger
        .close_abandoned(
            Abandon::Caps(&[u.key]),
            floor,
            nz(100),
        )
        .await
        .must();
    assert_eq!((swept.closed, swept.held), (2, usd(20)));
    for id in [held_root.id, held_kid.id] {
        assert_eq!(
            charge(fx, id).await,
            crate::reads::Charge::Unknown { bound: hold(10) }
        );
    }
}

/// (e) the root's `Capped.spent` is `spend(Cap(&key))` and counts nested spend exactly once.
async fn root_figure_counts_nested_once(fx: &Fixture) {
    let n = count();
    let r = rig(fx, usd(1_000_000)).await;
    let k = key();
    let Capped { value, cap_spent: spent } = r
        .allowance
        .with_work(&k, async |spend| {
            pay_stated(&spend, 100, 70, &n).await.must();
            let n1 = spend
                .with_cap(usd(1_000), async |s1| {
                    pay_stated(&s1, 50, 30, &n).await.must();
                    s1.with_cap(usd(500), async |s2| {
                        pay_stated(&s2, 40, 20, &n).await.must().paid_ref
                    })
                    .await
                    .must()
                    .cap_spent
                })
                .await
                .must();
            (n1.cap_spent, n1.value)
        })
        .await
        .must();
    assert_eq!(value, (Spent::Sealed(fin(50)), Spent::Sealed(fin(20))));
    assert_eq!(spent, Spent::Sealed(fin(120)));
    assert_eq!(final_of(fx, &k).await, fin(120));
    let all = fx.ledger.spend(Scope::Cap(k)).await.must();
    assert_eq!(all.parts().reservations, 3, "each call once");
}

/// (f) depth 3 opens, the fourth level is TooDeep; ExceedsParent writes nothing.
async fn depth_and_exceeds_parent(fx: &Fixture) {
    let u = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    let rows = meter_rows(fx, u.aid).await;
    let too_big = fx
        .engine
        .open_nested(u.root, usd(1_000_001), None)
        .await
        .must_err();
    assert_eq!(
        too_big,
        NestError::ExceedsParent {
            parent: usd(1_000_000),
            asked: usd(1_000_001)
        }
    );
    let n1 = fx.engine.open_nested(u.root, usd(600), None).await.must();
    let after_one = meter_rows(fx, u.aid).await;
    assert_eq!(
        after_one,
        rows.map(|r| r + 1),
        "only the nested cap that opened wrote a row"
    );
    let e = fx.engine.open_nested(n1, usd(601), None).await.must_err();
    assert_eq!(
        e,
        NestError::ExceedsParent {
            parent: usd(600),
            asked: usd(601)
        }
    );
    assert_eq!(meter_rows(fx, u.aid).await, after_one);
    let n2 = fx.engine.open_nested(n1, usd(600), None).await.must();
    let n3 = fx.engine.open_nested(n2, usd(600), None).await.must();
    assert_eq!(
        fx.engine.open_nested(n3, usd(1), None).await.must_err(),
        NestError::TooDeep
    );
    assert_eq!(meter_rows(fx, u.aid).await, rows.map(|r| r + 3));
}

/// (g) a `pay_once` key used under a nested cap of one attempt and retried in a nested cap of
/// another attempt of the same allowance is `Skipped`.
async fn owner_survives_attempts_and_nesting(fx: &Fixture) {
    let n = count();
    let r = rig(fx, usd(1_000_000)).await;
    let id = new_key();
    let once_in_new_attempt = || async {
        r.allowance
            .with_work(&key(), async |s| {
                s.with_cap(usd(1_000), async |sub| {
                    sub.pay_once(id, price(10), eff_with(CallCost::stated(usd(10)), &n))
                        .await
                })
                .await
                .must()
                .value
            })
            .await
            .must()
            .value
    };
    once_in_new_attempt()
        .await
        .must()
        .sent()
        .must_with("the first attempt dispatches");
    let used = match once_in_new_attempt().await.must() {
        Once::Skipped(u) => u,
        Once::Sent(_) => panic!("the second attempt must meet the first one's row"),
    };
    assert_eq!(used.prior, Prior::Billed(usd(10)));
    assert_eq!(seen(&n), 1, "one dispatch across both attempts");
}

/// (h) a nested open that races its parent's seal creates no row under a sealed parent: the open
/// is held before its insert, the parent seals, then the open runs.
async fn nested_open_after_parent_seal(fx: &Fixture) {
    let u = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    let rows = meter_rows(fx, u.aid).await;
    fx.st.push(Script::StallBefore(Op::OpenNested));
    let racing = fx.engine.open_nested(u.root, usd(1_000), None);
    let sealer = async {
        fx.engine.seal(u.root).await.must();
        fx.st.release_for_suite(Op::OpenNested);
    };
    let (opened, ()) = futures_util::future::join(racing, sealer).await;
    assert_eq!(
        opened.must_err(),
        NestError::Sealed {
            reason: SealReason::Finished
        }
    );
    assert_eq!(
        meter_rows(fx, u.aid).await,
        rows,
        "no row under a sealed parent"
    );
}

// ---- C60 ---------------------------------------------------------------------------------------

pub(in crate::contract) async fn c60(fx: &Fixture) {
    let n = count();

    // (a) a live Spend reserves between the seal's wait and its locks. Settled before the locks:
    // the figure is Final; held across them: Open with the held row, never Final over it.
    let r = rig(fx, usd(1_000_000)).await;
    let (k, slot, before) = (key(), Slot::default(), seals(fx));
    fx.st.push(Script::StallBefore(Op::Seal));
    let sealing = r.allowance.with_work(&k, async |spend| leak(&slot, &spend));
    let racer = async {
        wait_for_seal_call(fx, before).await;
        pay_stated(&taken(&slot), 40, 25, &n).await.must();
        fx.flush().await;
        fx.st.release_for_suite(Op::Seal);
    };
    let (capped, ()) = futures_util::future::join(sealing, racer).await;
    assert_eq!(capped.must().cap_spent, Spent::Sealed(fin(25)));
    assert_eq!(
        seals(fx),
        before + 1,
        "the seal reads once: no attempt loop"
    );
    let runs = count();
    let e = stopped(
        taken(&slot)
            .pay(price(1), ok_with(CallCost::free(), &runs))
            .await,
    );
    assert_eq!(
        (e, seen(&runs)),
        (
            Stopped::Sealed {
                reason: SealReason::Finished
            },
            0
        ),
        "after the locks the same Spend is refused"
    );

    let r = rig(fx, usd(1_000_000)).await;
    let (k, slot, before) = (key(), Slot::default(), seals(fx));
    let (gate, runs) = (Arc::new(Notify::new()), count());
    fx.st.push(Script::StallBefore(Op::Seal));
    let sealing = r.allowance.with_work(&k, async |spend| leak(&slot, &spend));
    let racer = async {
        wait_for_seal_call(fx, before).await;
        let call = spawn_gated(&taken(&slot), 40, 25, &gate, &runs);
        started(&runs).await;
        fx.st.release_for_suite(Op::Seal);
        call
    };
    let (capped, call) = futures_util::future::join(sealing, racer).await;
    let open = Sum::Open {
        floor: crate::reads::Floor::new(Usd::ZERO),
        ceiling: crate::reads::Ceiling::new(usd(40)),
        listed: Usd::ZERO,
        open_calls: 1,
        unknown_calls: 0,
    };
    assert_eq!(capped.must().cap_spent, Spent::Sealed(open));
    assert_eq!(
        fx.ledger.spend(Scope::Cap(k)).await.must().sum(),
        open,
        "the figure is the family's under the locks"
    );
    gate.notify_one();
    call.done().await;
    assert_eq!(final_of(fx, &k).await, fin(25), "the late settle lands");

    // (b) a unit that keeps spending from a spawned task: the seal completes, later calls stop.
    let r = rig(fx, usd(1_000_000)).await;
    let (k, ok) = (key(), Arc::new(AtomicUsize::new(0)));
    let Capped {
        value: (task,),
        cap_spent: spent,
    } = r
        .allowance
        .with_work(&k, async |spend| {
            let task = tokio::spawn({
                let (spend, ok, n) = (spend.clone(), ok.clone(), count());
                async move {
                    loop {
                        match pay_stated(&spend, 2, 1, &n).await {
                            Ok(_) => {
                                ok.fetch_add(1, Ordering::SeqCst);
                                tokio::time::sleep(Duration::from_millis(1)).await;
                            }
                            Err(e) => break e,
                        }
                    }
                }
            });
            started(&ok).await;
            (task,)
        })
        .await
        .must();
    let sealed = match spent {
        Spent::Sealed(sum) => sum,
        Spent::Unread { fault } => panic!("the seal must complete: {fault:?}"),
    };
    let ended = task.await.must();
    assert!(
        matches!(
            ended,
            PayError::Stopped(Stopped::Sealed {
                reason: SealReason::Finished
            })
        ),
        "{ended:?}"
    );
    let total = match final_of(fx, &k).await {
        Sum::Final { total, .. } => total,
        open @ Sum::Open { .. } => panic!("everything settled, yet {open:?}"),
    };
    assert_eq!(
        total,
        usd(i64::try_from(seen(&ok)).must()),
        "each Ok call counted once"
    );
    let (floor, ceiling) = sealed.bounds_usd();
    assert!(
        floor <= total && total <= ceiling,
        "{sealed:?} vs {total:?}"
    );

    // (c) a reserve then a void before the seal passes: voided money is in no sum.
    let r = rig(fx, usd(1_000_000)).await;
    let (k, before) = (key(), seals(fx));
    fx.st.push(Script::StallBefore(Op::Seal));
    let sealing = r.allowance.with_work(&k, async |_spend| {});
    let racer = async {
        wait_for_seal_call(fx, before).await;
        let route = Route::Cap(k.meter());
        let res = admit(fx, &route, 5).await;
        let v = fx
            .engine
            .void(res.id, res.hold, &route, res.proof())
            .await
            .must();
        assert!(matches!(v, Voided::Released { .. }), "{v:?}");
        fx.st.release_for_suite(Op::Seal);
    };
    let (capped, ()) = futures_util::future::join(sealing, racer).await;
    assert_eq!(capped.must().cap_spent, Spent::Sealed(fin(0)));
}
