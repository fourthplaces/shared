use crate::{store::Route, Builder, Ctx, Event, Failure, Outcome, Settled};
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::{any::TypeId, sync::Arc};

#[doc(hidden)]
pub struct Handler<I, C> {
    name: &'static str,
    max_attempts: u32,
    call: fn(I, C) -> BoxFuture<'static, Result<(), Failure>>,
}
impl<I, C> Handler<I, C> {
    pub const fn new(
        name: &'static str,
        max_attempts: u32,
        call: fn(I, C) -> BoxFuture<'static, Result<(), Failure>>,
    ) -> Self {
        Self {
            name,
            max_attempts,
            call,
        }
    }
}
#[doc(hidden)]
pub trait Registration<E, D>: sealed::Sealed {
    fn register(self, builder: &mut Builder<D>);
}
mod sealed {
    pub trait Sealed {}
}
impl<I, C> sealed::Sealed for Handler<I, C> {}
pub(crate) type Invoke<D> =
    dyn Fn(Value, Outcome, Ctx<D>) -> BoxFuture<'static, Result<(), Failure>> + Send + Sync;
pub(crate) struct Registered<D> {
    pub route: Route,
    pub event_type: TypeId,
    pub invoke: Arc<Invoke<D>>,
}
impl<E: Event, D: Send + Sync + 'static> Registration<E, D> for Handler<Arc<E>, Ctx<D>> {
    fn register(self, builder: &mut Builder<D>) {
        builder.add(Registered {
            route: Route {
                event: E::NAME.into(),
                handler: self.name.into(),
                completion: false,
                max_attempts: self.max_attempts,
            },
            event_type: TypeId::of::<E>(),
            invoke: Arc::new(move |value, _, ctx| {
                Box::pin(async move {
                    let event = serde_json::from_value(value).map_err(Failure::permanent)?;
                    (self.call)(Arc::new(event), ctx).await
                })
            }),
        });
    }
}
impl<E: Event, D: Send + Sync + 'static> Registration<Settled<E>, D>
    for Handler<Settled<E>, Ctx<D>>
{
    fn register(self, builder: &mut Builder<D>) {
        builder.add(Registered {
            route: Route {
                event: E::NAME.into(),
                handler: self.name.into(),
                completion: true,
                max_attempts: self.max_attempts,
            },
            event_type: TypeId::of::<E>(),
            invoke: Arc::new(move |value, outcome, ctx| {
                Box::pin(async move {
                    let event = serde_json::from_value(value).map_err(Failure::permanent)?;
                    (self.call)(
                        Settled {
                            event: Arc::new(event),
                            outcome,
                        },
                        ctx,
                    )
                    .await
                })
            }),
        });
    }
}
