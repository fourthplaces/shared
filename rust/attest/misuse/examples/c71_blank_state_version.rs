// EXPECT: RUNTIME
// MISUSE: a blank state version. Refused when the Versioned is built (no row can carry it).
use misuse::*;
fn main() {
    let blank = Versioned::new("rules", " ", ()).is_err() && Versioned::new("", "1", ()).is_err();
    let latest = Versioned::new("rules", "latest", ()).is_ok();
    if blank { runtime(&format!("blank state refused at construction (a 'latest' version string is still accepted: {latest}; no word-list gates)")); } else { silent("design", "blank accepted"); }
}
