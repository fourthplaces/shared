use budget::*;

const PRICE: Price = Price::lit("0.005");
// The adapter's own claim, checked at compile time for being made at all: who says a refused request
// did nothing, and where. Without it an error is never free.
const NOT_QUEUED: NotActedOn = NotActedOn::documented("chat vendor", "https://vendor.invalid/errors (a 4xx is not queued)");
struct Client;
#[derive(Debug)]
struct ChatReply { usage_cost: Option<Usd> }
#[derive(Debug)]
enum WireError { Billed { cost: Usd }, Unbilled, Timeout }
impl Metered for ChatReply {
    type Kind = Repeatable;
    fn cost(&self) -> CallCost { match self.usage_cost { Some(c) => CallCost::stated(c), None => CallCost::unknown() } }
}
impl MeteredErr for WireError {
    fn cost(&self) -> FailCost { match self { Self::Billed { cost, .. } => FailCost::stated(*cost), Self::Unbilled => FailCost::not_acted_on(NOT_QUEUED), _ => FailCost::unknown() } }
}
impl Client { async fn chat(&self, _req: &str) -> Result<ChatReply, WireError> { Ok(ChatReply { usage_cost: None }) } }
#[derive(Clone)] struct Handle(std::sync::Arc<Client>);

async fn chat(spend: &Spend, c: Handle, req: String) -> Result<Billed<ChatReply>, PayError<WireError>> {
    spend.pay(PRICE, move || async move { c.0.chat(&req).await }).await
}

const MISS: MissFactor = MissFactor::from_per_mille(150);
async fn estimated(spend: &Spend, c: Handle, req: String, estimated: Usd, out: Usd) -> Result<Billed<ChatReply>, PayError<WireError>> {
    spend.pay(Hold::split(Split { estimated, enforced: out, miss: MISS })?, move || async move { c.0.chat(&req).await }).await
}
async fn quoted(spend: &Spend, c: Handle, req: String, quote: Usd) -> Result<Billed<ChatReply>, PayError<WireError>> {
    spend.pay(Price::new(quote)?, move || async move { c.0.chat(&req).await }).await
}

// J2/J3: a foreign geocoder, reply wrapped once in MeteredReply, error wrapped once in MeteredFailure.
struct Geo; struct Place; #[derive(Debug)] struct GeoError; struct Query;
impl Geo { async fn geocode(&self, _q: Query) -> Result<Place, GeoError> { Ok(Place) } }
async fn geocode(spend: &Spend, client: std::sync::Arc<Geo>, q: Query) -> Result<Billed<MeteredReply<Place>>, PayError<MeteredFailure<GeoError>>> {
    spend.pay(PRICE, move || async move { client.geocode(q).await.map(|r| MeteredReply::new(r, CallCost::at_price(PRICE))).map_err(|e| MeteredFailure::new(e, FailCost::unknown())) }).await
}
async fn handle(spend: &Spend, client: std::sync::Arc<Geo>, q: Query) {
    match geocode(spend, client, q).await {
        Ok(b) => { let _paid = b.paid_ref.uuid(); let _place: Place = b.value.into_inner(); }
        Err(PayError::OutOfMoney(e)) => { let _ = (e.limit.name(), e.cap.micro_usd(), e.settled.micro_usd(), e.unconfirmed.micro_usd(), e.asked.micro_usd()); }
        Err(PayError::Stopped(s)) => { if s.is_bug() { tracing_free(); } }
        Err(PayError::Call { error, paid_ref }) => { let _ = (paid_ref.uuid(), error.into_inner()); }
    }
}
fn tracing_free() {}

// J4: pay_once with the nested prior match, and the `.sent()` one-liner.
const SMS_PRICE: Price = Price::lit("0.0079");
#[derive(Debug)] struct Sent { billed: Option<Usd> }
impl Metered for Sent { type Kind = Effect; fn cost(&self) -> CallCost { match self.billed { Some(c) => CallCost::stated(c), None => CallCost::at_price(SMS_PRICE) } } }
#[derive(Debug)] enum SmsError { Rejected, Timeout }
impl MeteredErr for SmsError { fn cost(&self) -> FailCost { match self { Self::Rejected => FailCost::not_acted_on(NOT_QUEUED), _ => FailCost::unknown() } } }
async fn send(spend: &Spend, key: ReservationId) {
    match spend.pay_once(key, SMS_PRICE, move || async move { Ok::<Sent, SmsError>(Sent { billed: None }) }).await {
        Ok(Once::Sent(b)) => { let _ = b.paid_ref; }
        Ok(Once::Skipped(Skipped { prior, paid_ref })) => match prior {
            Prior::Billed(_) => {}
            Prior::Voided { retry_under } => { let _ = retry_under; }
            Prior::Undecided(why) => { let _ = (paid_ref, why); }
        },
        Err(PayError::Stopped(_)) => {}
        Err(PayError::OutOfMoney(_)) => {}
        Err(PayError::Call { .. }) => {}
    }
}
async fn sent_only(spend: &Spend, key: ReservationId) -> Result<(), String> {
    let billed = spend.pay_once(key, SMS_PRICE, move || async move { Ok::<Sent, SmsError>(Sent { billed: None }) }).await.map_err(|_| "refused".to_owned())?.sent().map_err(|used| format!("{:?}", used.prior))?;
    let _ = billed;
    Ok(())
}

fn main() {}
