use futures_util::{stream, FutureExt, StreamExt};
use live_view::*;
use serde::{Deserialize, Serialize};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use tokio::sync::{broadcast, Notify};

#[derive(Clone, Serialize)]
struct AisleQuery(u32);
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct Stock {
    id: u32,
    quantity: u32,
}
type StockList = Vec<Stock>;
type StockPatch = Vec<Splice<Stock>>;
type Inventory = Arc<dyn LiveView<AisleQuery, StockList, StockPatch>>;

struct Warehouse {
    rows: Arc<Mutex<Option<StockList>>>,
    events: broadcast::Sender<()>,
    reads: Arc<AtomicUsize>,
    gate: Arc<Notify>,
}
impl Warehouse {
    fn new() -> Self {
        Self {
            rows: Arc::new(Mutex::new(Some(vec![Stock { id: 1, quantity: 2 }]))),
            events: broadcast::channel(4).0,
            reads: Default::default(),
            gate: Default::default(),
        }
    }
    fn view(&self, reader: &str, hold_first: bool) -> Inventory {
        let (rows, events, count, gate) = (
            self.rows.clone(),
            self.events.clone(),
            self.reads.clone(),
            self.gate.clone(),
        );
        Arc::new(host().define(
            binding(reader, "stock/v1"),
            move |_| {
                let old = count.fetch_add(1, Ordering::SeqCst);
                let (rows, gate) = (rows.clone(), gate.clone());
                async move {
                    let state = rows.lock().unwrap().clone().ok_or(ReadError::Revoked);
                    if hold_first && old == 0 {
                        gate.notified().await
                    }
                    state
                }
                .boxed()
            },
            move |_| {
                Box::pin(stream::unfold(events.subscribe(), |mut rx| async move {
                    let wake = match rx.recv().await {
                        Ok(()) => Wakeup::Changed,
                        Err(broadcast::error::RecvError::Lagged(_)) => Wakeup::CatchUp,
                        Err(_) => return None,
                    };
                    Some((wake, rx))
                }))
            },
            Some(Arc::new(ordered_list(|s: &Stock| s.id))),
        ))
    }
    fn set(&self, state: Option<StockList>) {
        *self.rows.lock().unwrap() = state;
        let _ = self.events.send(());
    }
}
fn host() -> Host {
    Host::new(HmacSigner::new(&[7; 32]))
}
fn binding(reader: &str, repr: &str) -> Binding {
    Binding {
        reader: reader.into(),
        authority_scope: "north".into(),
        representation: repr.into(),
    }
}

#[tokio::test]
async fn warehouse_resume_and_two_hops() {
    let db = Warehouse::new();
    let q = AisleQuery(1);
    let inventory = db.view("Pat", false);
    let current = inventory.read(q.clone()).await.unwrap();
    let mut watch = proxy(inventory.clone()).watch(q.clone(), None);
    assert_eq!(
        watch.next().await.unwrap().unwrap(),
        Frame::Replace {
            cursor: current.cursor.clone(),
            value: current.value.clone(),
            truncated: false,
        }
    );
    let resume = |view: Inventory, q| view.watch(q, Some(current.cursor.clone()));
    assert!(matches!(
        resume(db.view("Pat", false), q.clone()).next().await,
        Some(Ok(Frame::Unchanged { .. }))
    ));
    for (reader, aisle) in [("Sam", 1), ("Pat", 2)] {
        assert!(matches!(
            resume(db.view(reader, false), AisleQuery(aisle))
                .next()
                .await,
            Some(Ok(Frame::Replace { .. }))
        ));
    }
    let page = project(
        host(),
        binding("Pat", "label/v1"),
        inventory.clone(),
        |s| s[0].quantity.to_string(),
        Some(Arc::new(text_splice())),
    );
    let mut second = page.watch(q.clone(), None);
    let before = page.read(q.clone()).await.unwrap();
    assert_ne!(before.cursor, current.cursor);
    assert!(matches!(
        second.next().await,
        Some(Ok(Frame::Replace { .. }))
    ));
    db.set(Some(vec![Stock { id: 1, quantity: 9 }]));
    for_same(
        &*inventory,
        q.clone(),
        current,
        watch.next().await.unwrap().unwrap(),
    )
    .await;
    let frame = second.next().await.unwrap().unwrap();
    assert!(matches!(frame, Frame::Patch { .. }));
    assert_eq!(
        reduce_frame(Some(before), frame, |s, p| page.apply(s, p)),
        Applied::Ready(page.read(q.clone()).await.unwrap())
    );
    db.set(Some(vec![Stock { id: 1, quantity: 9 }]));
    assert!(watch.next().now_or_never().is_none());
    db.set(Some(vec![Stock {
        id: 1,
        quantity: 42,
    }]));
    db.set(None);
    assert_eq!(second.next().await, Some(Ok(Frame::Revoke)));
    assert_eq!(watch.next().await, Some(Ok(Frame::Revoke)));
    assert!(second.next().await.is_none() && watch.next().await.is_none());
    assert_eq!(
        inventory.watch(q, None).next().await,
        Some(Err(LiveViewError::NotFound))
    );
}
async fn for_same(
    view: &dyn LiveView<AisleQuery, StockList, StockPatch>,
    q: AisleQuery,
    old: Snapshot<StockList>,
    frame: Frame<StockList, StockPatch>,
) {
    assert!(matches!(frame, Frame::Patch { .. }));
    assert_eq!(
        reduce_frame(Some(old), frame, |s, p| view.apply(s, p)),
        Applied::Ready(view.read(q).await.unwrap())
    );
}
#[tokio::test]
async fn fifty_wakes_during_first_read_are_one_trailing_read() {
    let db = Warehouse::new();
    let mut watch = db.view("Pat", true).watch(AisleQuery(1), None);
    assert!(watch.next().now_or_never().is_none());
    for i in 1..=50 {
        db.set(Some(vec![Stock { id: 1, quantity: i }]))
    }
    db.gate.notify_one();
    let Some(Ok(Frame::Replace { value, .. })) = watch.next().await else {
        panic!()
    };
    assert_eq!(value[0].quantity, 50);
    assert_eq!(db.reads.load(Ordering::SeqCst), 2);
    drop(watch);
    assert_eq!(db.events.receiver_count(), 0);
}
#[tokio::test]
async fn snapshot_only_canonical_maps() {
    use std::collections::HashMap;
    let v: Defined<(), HashMap<String, i32>> = host().define(
        binding("A", "map"),
        |()| async { Ok(HashMap::from([("a".into(), 1), ("b".into(), 2)])) }.boxed(),
        |_| Box::pin(stream::pending()),
        None,
    );
    let first = v.read(()).await.unwrap();
    for _ in 0..24 {
        assert_eq!(v.read(()).await.unwrap().cursor, first.cursor)
    }
    assert!(matches!(
        v.watch((), Some(first.cursor)).next().await,
        Some(Ok(Frame::Unchanged { .. }))
    ));
}

#[tokio::test]
async fn a_silent_diff_preserves_the_last_delivered_patch_base() {
    // A scanner displays availability in cases of ten.
    struct Cases;
    impl Codec<u32, u32> for Cases {
        fn diff(&self, before: &u32, after: &u32) -> Option<u32> {
            (before / 10 != after / 10).then_some(*after)
        }
        fn apply(&self, _: &u32, patch: &u32) -> Option<u32> {
            Some(*patch)
        }
    }
    let db = Warehouse::new();
    let page = project(
        host(),
        binding("Pat", "cases/v1"),
        db.view("Pat", false),
        |stock| stock[0].quantity,
        Some(Arc::new(Cases)),
    );
    let mut watch = page.watch(AisleQuery(1), None);
    let Some(Ok(Frame::Replace { cursor, .. })) = watch.next().await else {
        panic!("missing initial snapshot")
    };
    db.set(Some(vec![Stock { id: 1, quantity: 8 }]));
    assert!(watch.next().now_or_never().is_none());
    db.set(Some(vec![Stock {
        id: 1,
        quantity: 12,
    }]));
    assert!(matches!(watch.next().await,Some(Ok(Frame::Patch{base,patch:12,..})) if base==cursor));
}

#[tokio::test]
async fn bounded_truncation_propagates_across_snapshots_patches_and_projections() {
    let items: Arc<Mutex<Vec<Stock>>> = Arc::new(Mutex::new(vec![
        Stock { id: 1, quantity: 10 },
        Stock { id: 2, quantity: 20 },
        Stock { id: 3, quantity: 30 },
    ]));
    let (events, _) = broadcast::channel::<()>(8);
    let cap = 2usize;

    let items_r = items.clone();
    let events_r = events.clone();
    let upstream: Inventory = Arc::new(host().define_bounded(
        binding("Pat", "stock_bounded/v1"),
        move |_| {
            let rows = items_r.lock().unwrap().clone();
            async move { Ok(Bounded::from_limit(rows, cap)) }.boxed()
        },
        move |_| {
            Box::pin(stream::unfold(events_r.subscribe(), |mut rx| async move {
                rx.recv().await.ok().map(|()| (Wakeup::Changed, rx))
            }))
        },
        Some(Arc::new(ordered_list(|s: &Stock| s.id))),
    ));

    let projected = project(
        host(),
        binding("Pat", "stock_projected/v1"),
        upstream.clone(),
        |rows: &StockList| {
            rows.iter()
                .map(|r| Stock {
                    id: r.id,
                    quantity: r.quantity * 10,
                })
                .collect::<StockList>()
        },
        Some(Arc::new(ordered_list(|s: &Stock| s.id))),
    );

    // 1. Over cap (3 > 2): read & initial watch frame carry truncated=true.
    let snap = projected.read(AisleQuery(1)).await.unwrap();
    assert_eq!(snap.value.len(), 2);
    assert!(snap.truncated);
    let snap_json = serde_json::to_string(&snap).unwrap();
    assert!(snap_json.contains("\"truncated\":true"));

    // Resuming with matching cursor yields Unchanged and preserves truncated=true.
    let mut resumed = projected.watch(AisleQuery(1), Some(snap.cursor.clone()));
    let unchanged = resumed.next().await.unwrap().unwrap();
    assert_eq!(
        unchanged,
        Frame::Unchanged {
            cursor: snap.cursor.clone()
        }
    );
    let Applied::Ready(kept) = reduce_frame(Some(snap.clone()), unchanged, |s, p| projected.apply(s, p)) else {
        panic!("unchanged failed")
    };
    assert!(kept.truncated);

    // 2. Removing the hidden 3rd item (rows stay [1, 2], truncated flips true -> false)
    //    must change cursor and emit a frame clearing truncated=false.
    let mut watch = projected.watch(AisleQuery(1), None);
    let first = watch.next().await.unwrap().unwrap();
    let Applied::Ready(mut current) = reduce_frame(None, first, |s, p| projected.apply(s, p)) else {
        panic!("replace failed")
    };
    assert!(current.truncated);

    items.lock().unwrap().pop();
    let _ = events.send(());
    let cleared_frame = watch.next().await.unwrap().unwrap();
    let Applied::Ready(after_clear) = reduce_frame(Some(current.clone()), cleared_frame, |s, p| projected.apply(s, p)) else {
        panic!("clear failed")
    };
    assert!(!after_clear.truncated);
    assert_ne!(after_clear.cursor, current.cursor);
    let clear_json = serde_json::to_string(&after_clear).unwrap();
    assert!(!clear_json.contains("truncated"));
    current = after_clear;

    // 3. Re-exceeding cap while also mutating a visible item emits a Patch with truncated=true.
    {
        let mut guard = items.lock().unwrap();
        guard[0].quantity = 11;
        guard.push(Stock { id: 4, quantity: 40 });
    }
    let _ = events.send(());
    let patch_frame = watch.next().await.unwrap().unwrap();
    assert!(matches!(patch_frame, Frame::Patch { truncated: true, .. }));
    let Applied::Ready(after_patch) = reduce_frame(Some(current), patch_frame, |s, p| projected.apply(s, p)) else {
        panic!("patch failed")
    };
    assert!(after_patch.truncated);
    assert_eq!(after_patch.value[0].quantity, 110);

    // 4. Shrinking back below cap while mutating emits a Patch with truncated=false.
    {
        let mut guard = items.lock().unwrap();
        guard.pop();
        guard[0].quantity = 12;
    }
    let _ = events.send(());
    let shrink_frame = watch.next().await.unwrap().unwrap();
    assert!(matches!(shrink_frame, Frame::Patch { truncated: false, .. }));
    let Applied::Ready(after_shrink) = reduce_frame(Some(after_patch), shrink_frame, |s, p| projected.apply(s, p)) else {
        panic!("shrink patch failed")
    };
    assert!(!after_shrink.truncated);
    assert_eq!(after_shrink.value[0].quantity, 120);
}
