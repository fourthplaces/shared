use attest::*;
#[derive(Input, Clone)] #[input(kind = "g1.wrong.src.v1")] struct Src(String);
fn cc() -> Function<Src, String> {
    Function::new(origin!(), "cc", "13.2", |s: &Src| {
        // a compiler's most natural impurities: environment and the filesystem (#include)
        let opt = std::env::var("CC_OPT").unwrap_or_default();
        let hdr = std::fs::read_to_string(std::env::temp_dir().join("g1_hdr.h")).unwrap_or_default();
        Answer::Given(format!("{}|{opt}|{hdr}", s.0))
    }).unwrap()
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let f = cc(); let q = Src("main.c".into());
    std::env::set_var("CC_OPT", "-O0");
    std::fs::write(std::env::temp_dir().join("g1_hdr.h"), "#define V 1")?;
    let row = serde_json::to_string(&f.ask(&q)?)?;
    std::env::set_var("CC_OPT", "-O3");
    std::fs::write(std::env::temp_dir().join("g1_hdr.h"), "#define V 2")?;
    let s: Stored<String> = serde_json::from_str(&row)?;
    let cur = s.into_current(&f, &q);
    println!("env + header changed; stored row current? {}", cur.is_ok());
    println!("stored: {:?}\nwould now be: {:?}", serde_json::from_str::<serde_json::Value>(&row)?["answer"], f.ask(&q)?.given());
    Ok(())
}
