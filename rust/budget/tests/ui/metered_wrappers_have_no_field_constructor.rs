fn main() { let _ = budget::MeteredFailure(1u8, todo!()); let _ = budget::MeteredReply(1u8, todo!()); }
