fn needs<T: serde::Serialize>() {} fn main() { needs::<budget::Usd>(); }
