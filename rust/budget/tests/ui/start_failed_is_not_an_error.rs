use budget::*;
const P: Price = Price::lit("0.005");
async fn f(s: &Spend) -> Result<(), Box<dyn std::error::Error>> {
    s.with_room(P, |_job| async {}).await?;
    Ok(())
}
fn main() {}
