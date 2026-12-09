use crate::{reduce_frame, Applied, Bounded, Codec, Cursor, Frame, LiveViewError, Never, Snapshot};
use futures_util::{future::BoxFuture, stream::BoxStream, StreamExt};
use hmac::{Hmac, Mac};
use serde::Serialize;
use sha2::Sha256;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

pub type Frames<S, P> = BoxStream<'static, Result<Frame<S, P>, LiveViewError>>;
/// Dropping the read future or the stream cancels the operation and its subscription.
pub trait LiveView<Q, S, P = Never>: Send + Sync {
    fn read(&self, query: Q) -> BoxFuture<'_, Result<Snapshot<S>, LiveViewError>>;
    fn watch(&self, query: Q, since: Option<Cursor>) -> Frames<S, P>;
    fn apply(&self, _: &S, _: &P) -> Option<S> {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ReadError {
    Revoked,
    Failed(LiveViewError),
}
impl From<ReadError> for LiveViewError {
    fn from(err: ReadError) -> Self {
        match err {
            ReadError::Revoked => Self::NotFound,
            ReadError::Failed(e) => e,
        }
    }
}
#[derive(Clone, Copy, Debug)]
pub enum Wakeup {
    Changed,
    CatchUp,
}
pub type Wakeups = BoxStream<'static, Wakeup>;

pub trait Signer: Send + Sync {
    fn sign(&self, data: &[u8]) -> Cursor;
}
pub struct HmacSigner(Vec<u8>);
impl HmacSigner {
    pub fn new(key: &[u8; 32]) -> Self {
        Self(key.to_vec())
    }
}
impl Signer for HmacSigner {
    fn sign(&self, data: &[u8]) -> Cursor {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.0).expect("HMAC accepts a 32-byte key");
        mac.update(data);
        Cursor(format!("{:x}", mac.finalize().into_bytes()))
    }
}
#[derive(Clone, Serialize)]
pub struct Binding {
    pub reader: String,
    pub authority_scope: String,
    pub representation: String,
}
fn fingerprint<T: Serialize>(value: &T) -> Result<[u8; 32], LiveViewError> {
    let mut canonical = serde_json::to_value(value).map_err(|_| LiveViewError::Refused)?;
    canonical.sort_all_objects();
    let bytes = serde_json::to_vec(&canonical).map_err(|_| LiveViewError::Refused)?;
    Ok(*blake3::hash(&bytes).as_bytes())
}
const CURSOR_PAIR_CAP: usize = 4096;

/// Bounded FIFO map from `(binding_fingerprint, downstream_cursor)` to `upstream_cursor`.
/// Holds opaque cursor strings only — never caches snapshot bytes or row payloads.
#[derive(Default)]
struct CursorPairs {
    map: HashMap<([u8; 32], String), Cursor>,
    order: VecDeque<([u8; 32], String)>,
}

impl CursorPairs {
    fn insert(&mut self, scope: [u8; 32], downstream: Cursor, upstream: Cursor) {
        let key = (scope, downstream.0);
        if self.map.insert(key.clone(), upstream).is_none() {
            self.order.push_back(key);
            while self.order.len() > CURSOR_PAIR_CAP {
                if let Some(oldest) = self.order.pop_front() {
                    self.map.remove(&oldest);
                }
            }
        }
    }

    fn get(&self, scope: [u8; 32], downstream: &Cursor) -> Option<Cursor> {
        self.map.get(&(scope, downstream.0.clone())).cloned()
    }
}

#[derive(Clone)]
pub struct Host {
    signer: Arc<dyn Signer>,
    pairs: Arc<Mutex<CursorPairs>>,
}
type Read<Q, S> = Arc<dyn Fn(Q) -> BoxFuture<'static, Result<Bounded<S>, ReadError>> + Send + Sync>;
type Topics<Q> = Arc<dyn Fn(&Q) -> Wakeups + Send + Sync>;
type Patcher<S, P> = Option<Arc<dyn Codec<S, P>>>;
pub struct Defined<Q, S, P = Never> {
    host: Host,
    binding: Binding,
    read: Read<Q, S>,
    topics: Topics<Q>,
    codec: Patcher<S, P>,
}
impl Host {
    pub fn new(signer: impl Signer + 'static) -> Self {
        Self {
            signer: Arc::new(signer),
            pairs: Arc::new(Mutex::new(CursorPairs::default())),
        }
    }
    pub fn define<Q, S, P>(
        &self,
        binding: Binding,
        read: impl Fn(Q) -> BoxFuture<'static, Result<S, ReadError>> + Send + Sync + 'static,
        topics: impl Fn(&Q) -> Wakeups + Send + Sync + 'static,
        codec: Patcher<S, P>,
    ) -> Defined<Q, S, P>
    where
        S: Send + 'static,
    {
        self.define_bounded(
            binding,
            move |q| {
                let fut = read(q);
                Box::pin(async move { fut.await.map(Bounded::complete) })
            },
            topics,
            codec,
        )
    }
    pub fn define_bounded<Q, S, P>(
        &self,
        binding: Binding,
        read: impl Fn(Q) -> BoxFuture<'static, Result<Bounded<S>, ReadError>> + Send + Sync + 'static,
        topics: impl Fn(&Q) -> Wakeups + Send + Sync + 'static,
        codec: Patcher<S, P>,
    ) -> Defined<Q, S, P> {
        Defined {
            host: self.clone(),
            binding,
            read: Arc::new(read),
            topics: Arc::new(topics),
            codec,
        }
    }
    pub fn sign_value<Q: Serialize, S: Serialize>(
        &self,
        binding: &Binding,
        q: &Q,
        s: &S,
    ) -> Result<Cursor, LiveViewError> {
        self.cursor(binding, q, s, false)
    }
    /// Pair a downstream cursor with the upstream cursor that produced it under `binding`.
    pub fn pair_cursor(&self, binding: &Binding, downstream: &Cursor, upstream: &Cursor) {
        if let Ok(scope) = fingerprint(binding) {
            self.pairs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(scope, downstream.clone(), upstream.clone());
        }
    }
    /// Look up the upstream cursor paired with a downstream resume cursor under `binding`.
    pub fn upstream_cursor(&self, binding: &Binding, downstream: &Cursor) -> Option<Cursor> {
        let scope = fingerprint(binding).ok()?;
        self.pairs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(scope, downstream)
    }
    fn cursor<Q: Serialize, S: Serialize>(
        &self,
        binding: &Binding,
        q: &Q,
        s: &S,
        truncated: bool,
    ) -> Result<Cursor, LiveViewError> {
        let input = if truncated {
            fingerprint(&("live-view/v1", binding, fingerprint(q)?, fingerprint(s)?, true))?
        } else {
            fingerprint(&("live-view/v1", binding, fingerprint(q)?, fingerprint(s)?))?
        };
        Ok(self.signer.sign(&input))
    }
}

fn change<S: Clone, P>(
    baseline: &mut Option<Snapshot<S>>,
    since: Option<&Cursor>,
    next: Snapshot<S>,
    codec: Option<&dyn Codec<S, P>>,
) -> Option<Frame<S, P>> {
    let cursor = next.cursor.clone();
    let truncated = next.truncated;
    let frame = match baseline.as_ref() {
        None if since == Some(&cursor) => Frame::Unchanged { cursor },
        Some(old) if old.cursor == cursor => return None,
        Some(old) if codec.is_some() => match codec?.diff(&old.value, &next.value) {
            Some(patch) => Frame::Patch {
                base: old.cursor.clone(),
                cursor,
                patch,
                truncated,
            },
            None if old.truncated != next.truncated => Frame::Replace {
                cursor,
                value: next.value.clone(),
                truncated,
            },
            None => return None,
        },
        _ => Frame::Replace {
            cursor,
            value: next.value.clone(),
            truncated,
        },
    };
    *baseline = Some(next);
    Some(frame)
}

impl<Q, S, P> LiveView<Q, S, P> for Defined<Q, S, P>
where
    Q: Serialize + Send + Sync + Clone + 'static,
    S: Serialize + Clone + Send + Sync + 'static,
    P: Send + 'static,
{
    fn read(&self, q: Q) -> BoxFuture<'_, Result<Snapshot<S>, LiveViewError>> {
        Box::pin(async move {
            let Bounded { value, truncated } = (self.read)(q.clone()).await?;
            Ok(Snapshot {
                cursor: self.host.cursor(&self.binding, &q, &value, truncated)?,
                value,
                truncated,
            })
        })
    }
    fn apply(&self, s: &S, p: &P) -> Option<S> {
        self.codec.as_ref()?.apply(s, p)
    }
    fn watch(&self, q: Q, since: Option<Cursor>) -> Frames<S, P> {
        let mut wakes = (self.topics)(&q);
        let (read, host, binding, codec) = (
            self.read.clone(),
            self.host.clone(),
            self.binding.clone(),
            self.codec.clone(),
        );
        Box::pin(async_stream::try_stream! {
            let mut baseline=None;
            let mut needs_read=true;
            loop{
                if !needs_read && wakes.next().await.is_none(){Err(LiveViewError::Transport)?}
                let mut pending=read(q.clone());
                let mut dirty=false;
                let result=loop{
                    tokio::select!{
                        biased;
                        wake=wakes.next()=>{if wake.is_none(){break Err(ReadError::Failed(LiveViewError::Transport))}dirty=true;}
                        state=&mut pending=>break state,
                    }
                };
                // One candidate occupies this pull-driven stream. A wake during its
                // authorization/read fences it before the consumer can take its bytes.
                match result{
                    Err(ReadError::Revoked | ReadError::Failed(LiveViewError::NotFound)) if baseline.is_some() || since.is_some()=>{yield Frame::Revoke;break}
                    Err(e)=>Err(LiveViewError::from(e))?,
                    Ok(_) if dirty=>{needs_read=true;continue}
                    Ok(Bounded{value,truncated})=>{
                        let cursor=host.cursor(&binding,&q,&value,truncated)?;
                        needs_read=false;
                        if let Some(frame)=change(&mut baseline,since.as_ref(),Snapshot{cursor,value,truncated},codec.as_deref()){
                            yield frame
                        }
                    }
                }
            }
        })
    }
}
/// The supplied upstream is already bound to this request's authenticated reader.
pub fn proxy<Q, S, P>(upstream: Arc<dyn LiveView<Q, S, P>>) -> Arc<dyn LiveView<Q, S, P>> {
    upstream
}

pub fn project<Q, S, P, T, D>(
    host: Host,
    binding: Binding,
    upstream: Arc<dyn LiveView<Q, S, P>>,
    map: impl Fn(&S) -> T + Send + Sync + 'static,
    codec: Patcher<T, D>,
) -> impl LiveView<Q, T, D>
where
    Q: Clone + Serialize + Send + Sync + 'static,
    S: Clone + Send + Sync + 'static,
    P: Send + 'static,
    T: Serialize + Clone + Send + Sync + 'static,
    D: Send + 'static,
{
    Projection {
        host,
        binding,
        upstream,
        map: Arc::new(map),
        codec,
    }
}
struct Projection<Q, S, P, T, D> {
    host: Host,
    binding: Binding,
    upstream: Arc<dyn LiveView<Q, S, P>>,
    map: Arc<dyn Fn(&S) -> T + Send + Sync>,
    codec: Patcher<T, D>,
}
impl<Q, S, P, T, D> LiveView<Q, T, D> for Projection<Q, S, P, T, D>
where
    Q: Clone + Serialize + Send + Sync + 'static,
    S: Clone + Send + Sync + 'static,
    P: Send + 'static,
    T: Serialize + Clone + Send + Sync + 'static,
    D: Send + 'static,
{
    fn read(&self, q: Q) -> BoxFuture<'_, Result<Snapshot<T>, LiveViewError>> {
        Box::pin(async move {
            let upstream = self.upstream.read(q.clone()).await?;
            let value = (self.map)(&upstream.value);
            let truncated = upstream.truncated;
            let cursor = self.host.cursor(&self.binding, &q, &value, truncated)?;
            self.host.pair_cursor(&self.binding, &cursor, &upstream.cursor);
            Ok(Snapshot {
                cursor,
                value,
                truncated,
            })
        })
    }
    fn apply(&self, s: &T, p: &D) -> Option<T> {
        self.codec.as_ref()?.apply(s, p)
    }
    fn watch(&self, q: Q, since: Option<Cursor>) -> Frames<T, D> {
        let (host, binding, up, map, codec) = (
            self.host.clone(),
            self.binding.clone(),
            self.upstream.clone(),
            self.map.clone(),
            self.codec.clone(),
        );
        let paired_up = since
            .as_ref()
            .and_then(|c| host.upstream_cursor(&binding, c));
        let mut stream = up.watch(q.clone(), paired_up.clone());
        Box::pin(async_stream::try_stream! {
            let mut previous = None;
            let mut downstream = None;
            let mut resumed_unchanged = false;
            loop {
                let frame = match stream.next().await {
                    Some(Ok(frame)) => frame,
                    Some(Err(LiveViewError::NotFound))
                        if previous.is_none() && since.is_some() =>
                    {
                        yield Frame::Revoke;
                        break;
                    }
                    Some(Err(err)) => Err(err)?,
                    None => Err(LiveViewError::Transport)?,
                };
                if previous.is_none() {
                    if let Frame::Unchanged { cursor: ref up_cursor } = frame {
                        if let (Some(down_cursor), Some(expected_up)) = (&since, &paired_up) {
                            if up_cursor == expected_up {
                                resumed_unchanged = true;
                                yield Frame::Unchanged { cursor: down_cursor.clone() };
                                continue;
                            }
                        }
                    }
                }
                match reduce_frame(previous.take(), frame, |s, p| up.apply(s, p)) {
                    Applied::Revoked => { yield Frame::Revoke; break }
                    Applied::Reset => { stream = up.watch(q.clone(), None); }
                    Applied::Ready(s) => {
                        let up_cursor = s.cursor.clone();
                        let truncated = s.truncated;
                        let value = map(&s.value);
                        previous = Some(s);
                        let cursor = host.cursor(&binding, &q, &value, truncated)?;
                        host.pair_cursor(&binding, &cursor, &up_cursor);
                        if resumed_unchanged && since.as_ref() == Some(&cursor) {
                            downstream = Some(Snapshot { cursor, value, truncated });
                            continue;
                        }
                        let resume_since = if resumed_unchanged { None } else { since.as_ref() };
                        if let Some(f) = change(&mut downstream, resume_since, Snapshot { cursor, value, truncated }, codec.as_deref()) {
                            yield f;
                        }
                    }
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use tokio::sync::mpsc;

    struct FakeUpstream {
        seen_since: Arc<Mutex<Vec<Option<Cursor>>>>,
        reads: Arc<AtomicUsize>,
        rx: Mutex<Option<mpsc::UnboundedReceiver<Frame<u32, Never>>>>,
    }

    impl LiveView<(), u32, Never> for FakeUpstream {
        fn read(&self, _: ()) -> BoxFuture<'_, Result<Snapshot<u32>, LiveViewError>> {
            let reads = self.reads.clone();
            Box::pin(async move {
                reads.fetch_add(1, SeqCst);
                Ok(Snapshot {
                    cursor: Cursor("up-1".into()),
                    value: 42,
                    truncated: false,
                })
            })
        }

        fn watch(&self, _: (), since: Option<Cursor>) -> Frames<u32, Never> {
            self.seen_since.lock().unwrap().push(since);
            let mut rx = self.rx.lock().unwrap().take().expect("one watch");
            Box::pin(async_stream::try_stream! {
                while let Some(frame) = rx.recv().await {
                    yield frame;
                }
            })
        }
    }

    #[tokio::test]
    async fn projected_watch_propagates_paired_since_upstream() {
        let host = Host::new(HmacSigner::new(&[9u8; 32]));
        let binding = Binding {
            reader: "r1".into(),
            authority_scope: "s1".into(),
            representation: "front/v2".into(),
        };
        let seen_since = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = mpsc::unbounded_channel();
        let up = Arc::new(FakeUpstream {
            seen_since: seen_since.clone(),
            reads: Arc::new(AtomicUsize::new(0)),
            rx: Mutex::new(Some(rx)),
        });
        let proj = project::<_, _, _, _, Never>(host.clone(), binding.clone(), up, |v: &u32| v * 2, None);

        // First read pairs downstream cursor with upstream "up-1".
        let snap = proj.read(()).await.unwrap();
        assert_eq!(snap.value, 84);
        assert_eq!(
            host.upstream_cursor(&binding, &snap.cursor),
            Some(Cursor("up-1".into()))
        );

        // Watching with downstream `since` propagates `Some("up-1")` upstream and yields Unchanged.
        tx.send(Frame::Unchanged {
            cursor: Cursor("up-1".into()),
        })
        .unwrap();
        tx.send(Frame::Replace {
            cursor: Cursor("up-2".into()),
            value: 50,
            truncated: false,
        })
        .unwrap();

        let mut stream = proj.watch((), Some(snap.cursor.clone()));
        let f1 = stream.next().await.unwrap().unwrap();
        assert_eq!(f1, Frame::Unchanged { cursor: snap.cursor });
        assert_eq!(*seen_since.lock().unwrap(), vec![Some(Cursor("up-1".into()))]);

        let f2 = stream.next().await.unwrap().unwrap();
        match f2 {
            Frame::Replace {
                value,
                cursor,
                truncated,
            } => {
                assert_eq!(value, 100);
                assert!(!truncated);
                assert_eq!(
                    host.upstream_cursor(&binding, &cursor),
                    Some(Cursor("up-2".into()))
                );
            }
            other => panic!("expected replace, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn projected_watch_emits_revoke_when_resuming_after_cursor_pair_eviction() {
        struct RevokedUpstream;
        impl LiveView<(), u32, Never> for RevokedUpstream {
            fn read(&self, _: ()) -> BoxFuture<'_, Result<Snapshot<u32>, LiveViewError>> {
                Box::pin(async { Err(LiveViewError::NotFound) })
            }
            fn watch(&self, _: (), _since: Option<Cursor>) -> Frames<u32, Never> {
                Box::pin(futures_util::stream::once(std::future::ready(Err(
                    LiveViewError::NotFound,
                ))))
            }
        }

        // Fresh host simulates restart / cursor-pair eviction (`paired_up == None`).
        let host = Host::new(HmacSigner::new(&[9u8; 32]));
        let binding = Binding {
            reader: "r1".into(),
            authority_scope: "s1".into(),
            representation: "front/v2".into(),
        };
        let proj = project::<_, _, _, _, Never>(
            host,
            binding,
            Arc::new(RevokedUpstream),
            |v: &u32| *v,
            None,
        );

        // Fresh watch (no `since`) still returns NotFound.
        assert_eq!(
            proj.watch((), None).next().await,
            Some(Err(LiveViewError::NotFound))
        );

        // Reconnect carrying a stale downstream `since` cursor emits `Frame::Revoke` and terminates!
        let mut resumed = proj.watch((), Some(Cursor("stale-down-cursor".into())));
        assert_eq!(resumed.next().await, Some(Ok(Frame::Revoke)));
        assert!(resumed.next().await.is_none());
    }
}
